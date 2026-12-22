//! Le texte d'une info trafic : ce qui s'en lit, ce qui s'en compare, ce qui s'en publie.

use std::sync::LazyLock;

use gtfsrt_common::gtfs_rt::{Alert, LocalizedImage, TranslatedImage, TranslatedString, Translation};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::utils::html::{collapse_blank_lines, first_image, html_to_text};

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// Les mentions du CMS (cf. `NOISE`) dans un texte réduit à ses lettres et chiffres, en
/// minuscules : sans espaces, plus de lisière où s'arrêter, mais il ne s'agit plus que de comparer.
static SQUASHED_NOISE: LazyLock<Regex> =
    LazyLock::new(|| regex("infos?astuce|(?:2|deux)(?:i?[eèé]me|[eè]|nde?)infos?"));

/// Le titre et la description d'une info trafic.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertText {
    pub header_text: String,
    pub description_text: String,
}

/// Le texte d'une info trafic tel qu'il se lit : titre et description ramenés au texte (cf.
/// `html_to_text`), sans leurs liens, espaces compactés. Les liens sont des documents, que l'alerte
/// republie à part (`url`) : une réécriture ne les remplace pas. C'est sur lui qu'une réécriture se
/// fait, et à lui qu'elle se compare ensuite (cf. `same_alert_text`).
pub fn readable_alert_text(header_text: &str, description_text: &str) -> AlertText {
    static LINKS: LazyLock<Regex> = LazyLock::new(|| regex(r"(?is)<a(?-u:\b)[^>]*>.*?</a\s*>"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| regex(r"\s+"));
    let readable = |raw: &str| {
        let text = html_to_text(&LINKS.replace_all(raw, ""), None);
        SPACES.replace_all(&text, " ").trim().to_owned()
    };
    AlertText { header_text: readable(header_text), description_text: readable(description_text) }
}

/// Deux textes lisibles (cf. `readable_alert_text`) disent-ils la même chose ? Ils se comparent
/// réduits à leurs seules lettres et chiffres, en minuscules, sans les mentions du CMS.
///
/// Le flux amont rend parfois la même info sous un autre balisage — puces en texte ou en `<ul>`,
/// « 2ème info » devant ou derrière le numéro de ligne, plan en lien ou non —, et sert même, le temps
/// d'un relevé, ses descriptions dépouillées de leurs balises, éléments collés les uns aux autres
/// (« à nouvel avisTravaux rue… »). Ce n'est pas un nouveau texte, et une réécriture n'a pas à sauter
/// pour si peu (cf. `record_alerts`).
pub fn same_alert_text(a: &AlertText, b: &AlertText) -> bool {
    static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| regex(r"[^\p{L}\p{N}]"));
    let squash = |text: &str| {
        let letters = SEPARATORS.replace_all(&text.to_lowercase(), "").into_owned();
        SQUASHED_NOISE.replace_all(&letters, "").into_owned()
    };
    squash(&a.header_text) == squash(&b.header_text) && squash(&a.description_text) == squash(&b.description_text)
}

/// Ce qui a changé d'un texte lisible à l'autre, pour les journaux : le passage remplacé, entre ce qui
/// le précède et ce qui le suit en commun, champ par champ — « titre : …« avant » → « après »… ».
pub fn alert_text_change(before: &AlertText, after: &AlertText) -> String {
    let mut changes = Vec::new();
    if before.header_text != after.header_text {
        changes.push(format!("titre : {}", text_change(&before.header_text, &after.header_text)));
    }
    if before.description_text != after.description_text {
        changes.push(format!("description : {}", text_change(&before.description_text, &after.description_text)));
    }
    changes.join(" ; ")
}

fn text_change(a: &str, b: &str) -> String {
    const CONTEXT: usize = 30;
    const MAX: usize = 300;
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let text = |chars: &[char]| chars.iter().collect::<String>();
    let clip = |chars: &[char]| if chars.len() > MAX { format!("{}…", text(&chars[..MAX])) } else { text(chars) };

    let start = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let end = a[start..].iter().rev().zip(b[start..].iter().rev()).take_while(|(a, b)| a == b).count();
    let tail = a.len() - end;
    let before = if start > CONTEXT { format!("…{}", text(&a[start - CONTEXT..start])) } else { text(&a[..start]) };
    let after = if end > CONTEXT { format!("{}…", text(&a[tail..tail + CONTEXT])) } else { text(&a[tail..]) };
    format!("{before}« {} » → « {} »{after}", clip(&a[start..tail]), clip(&b[start..b.len() - end]))
}

/// Le type de média d'une image d'après l'extension de son adresse (`media_type` de `LocalizedImage`),
/// ou `None` pour une extension inconnue.
pub fn image_media_type(url: &str) -> Option<&'static str> {
    static EXTENSION: LazyLock<Regex> = LazyLock::new(|| regex(r"\.([a-zA-Z0-9]+)(?:[?#]|$)"));
    let extension = EXTENSION.captures(url)?.get(1)?.as_str().to_ascii_lowercase();
    // Les types d'image qu'on sait nommer, par extension : le champ `media_type` est obligatoire.
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// L'info trafic telle qu'on la republie : ses textes ramenés à du texte brut, et l'image que sa
/// description portait versée dans le champ `image` — la spécification GTFS-RT ne veut ni balise ni
/// image dans une `description_text`, quand le flux amont y verse le HTML de son CMS.
///
/// L'analyse, elle, garde le HTML : son cache et son découpage en éléments tiennent au texte d'origine
/// (cf. `AlertInput`), comme pour la page d'administration.
pub fn plain_alert(mut alert: Alert) -> Alert {
    let localized_image: Vec<LocalizedImage> = translations(&alert.description_text)
        .iter()
        .filter_map(|translation| {
            let url = first_image(translation.text.as_deref().unwrap_or(""))?;
            let media_type = image_media_type(&url)?;
            Some(LocalizedImage {
                url: Some(url),
                media_type: Some(media_type.to_owned()),
                language: translation.language.clone().filter(|language| !language.is_empty()),
            })
        })
        .collect();

    alert.header_text = plain(&alert.header_text, &alert.url, |text| text);
    alert.description_text = plain(&alert.description_text, &alert.url, |text| without_noise(&text));
    if alert.image.as_ref().is_none_or(|image| image.localized_image.is_empty()) && !localized_image.is_empty() {
        alert.image = Some(Box::new(TranslatedImage { localized_image }));
    }
    alert
}

pub fn translations(text: &Option<TranslatedString>) -> &[Translation] {
    text.as_ref().map_or(&[], |text| &text.translation)
}

/// Un texte de l'alerte ramené à du texte brut, langue par langue ; `None` s'il n'en reste rien.
fn plain(
    text: &Option<TranslatedString>,
    urls: &Option<TranslatedString>,
    clean: impl Fn(String) -> String,
) -> Option<TranslatedString> {
    let urls = translations(urls);
    // Le document que l'alerte porte déjà, dans la langue du texte, ou dans la première à défaut.
    let file_url = |language: &Option<String>| {
        urls.iter().find(|url| url.language == *language).or(urls.first()).and_then(|url| url.text.as_deref())
    };

    let translation: Vec<Translation> = translations(text)
        .iter()
        .filter_map(|translation| {
            let raw = translation.text.as_deref().unwrap_or("");
            let converted = clean(html_to_text(raw, file_url(&translation.language)));
            let language = translation.language.clone();
            (!converted.is_empty()).then_some(Translation { text: Some(converted), language })
        })
        .collect();
    (!translation.is_empty()).then_some(TranslatedString { translation })
}

/// Les mentions que le CMS amont colle aux descriptions sans rien en dire au voyageur, avec ou sans
/// crochets et quelle que soit la casse : « Info ASTUCE », « [2ème info] », « 2eme info »… La
/// ponctuation qui les introduit part avec (« Info ASTUCE : »). Les lisières empêchent de mordre sur
/// un mot voisin — « 2ème information » reste intacte.
static NOISE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(concat!(
        r"(?i)\[?[^\S\n]*(?<![\p{L}0-9])",
        r"(?:infos?[^\S\n]+astuce|(?:2|deux)[^\S\n]*(?:i?[eèé]me|[eè]|nde?)[^\S\n]+infos?)",
        r"(?!\p{L})[^\S\n]*\]?(?:[^\S\n]*[:–-](?=\s|$))?",
    ))
    .expect("valid pattern")
});

/// Une description débarrassée de ses mentions inutiles (cf. [`NOISE`]). Une ligne qui n'avait qu'elles
/// disparaît avec, sans laisser de ligne vide derrière elle, puis le texte est retaillé. Les autres
/// lignes restent telles quelles, espaces compris.
fn without_noise(text: &str) -> String {
    static GAPS: LazyLock<Regex> = LazyLock::new(|| regex(r"[^\S\n]{2,}"));
    let lines: Vec<String> = text
        .split('\n')
        .filter_map(|line| {
            let cleaned = NOISE.replace_all(line, " ");
            if cleaned == line {
                return Some(line.to_owned());
            }
            let trimmed = GAPS.replace_all(&cleaned, " ").trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .collect();
    collapse_blank_lines(&lines.join("\n")).trim().to_owned()
}

/// Les textes d'un champ, toutes langues à la suite.
pub fn join_translations(text: &Option<TranslatedString>) -> String {
    let texts = translations(text).iter().filter_map(|translation| translation.text.as_deref());
    texts.filter(|text| !text.is_empty()).collect::<Vec<_>>().join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_of_the_cms_disappear() {
        assert_eq!(without_noise("Info ASTUCE : travaux\n[2ème info]\nLigne 15"), "travaux\nLigne 15");
        assert_eq!(without_noise("2ème information du réseau"), "2ème information du réseau");
    }

    #[test]
    fn the_same_text_under_another_markup_is_the_same() {
        let a = readable_alert_text("[2ème info] 15 : déviation", "<ul><li>Du lundi</li><li>au mardi</li></ul>");
        let b = readable_alert_text("15 : déviation 2eme info", "Du lundiau mardi <a href=\"x\">plan.pdf</a>");
        assert!(same_alert_text(&a, &b));
        let c = readable_alert_text("15 : déviation", "Du lundi au mercredi");
        assert!(!same_alert_text(&a, &c));
        assert_eq!(text_change("du lundi au mardi", "du lundi au jeudi"), "du lundi au « mar » → « jeu »di");
    }
}
