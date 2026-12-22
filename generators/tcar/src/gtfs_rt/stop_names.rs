//! Le rapprochement des noms d'arrêt : la source, l'info trafic et le GTFS ne les écrivent pas pareil.

use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use crate::utils::memoize::Memo;

/// Au-delà, c'est le texte d'une info trafic et non un nom d'arrêt : il ne vaut pas d'être retenu.
const MEMOIZED_NAME_LENGTH: usize = 120;
const MEMO_LIMIT: usize = 5_000;
static NAMES: Memo<Arc<str>> = Memo::new(MEMO_LIMIT);
static TOKENS: Memo<Arc<[String]>> = Memo::new(MEMO_LIMIT);

/// Normalise un nom d'arrêt : minuscules, sans accents, alphanumérique compacté.
pub fn normalize_stop_name(name: &str) -> Arc<str> {
    if name.len() > MEMOIZED_NAME_LENGTH { compute_name(name) } else { NAMES.get(name, compute_name) }
}

fn compute_name(name: &str) -> Arc<str> {
    let mut normalized = String::with_capacity(name.len());
    let mut gap = false;
    let letters = name.nfd().filter(|char| !('\u{300}'..='\u{36f}').contains(char)).flat_map(char::to_lowercase);
    for char in letters {
        if char.is_ascii_lowercase() || char.is_ascii_digit() {
            if gap && !normalized.is_empty() {
                normalized.push(' ');
            }
            gap = false;
            normalized.push(char);
        } else {
            gap = true;
        }
    }
    normalized.into()
}

/// Mots-outils sans valeur discriminante, ignorés par `stop_name_tokens`.
const FILLER_WORDS: &[&str] = &["a", "au", "aux", "d", "de", "des", "du", "en", "et", "l", "la", "le", "les", "sur"];

/// Abréviations courantes de l'info trafic, développées avant comparaison.
fn expand_abbreviation(word: &str) -> &str {
    match word {
        "st" => "saint",
        "ste" => "sainte",
        "av" => "avenue",
        "bd" => "boulevard",
        "pl" | "pce" => "place",
        _ => word,
    }
}

/// Découpe un nom d'arrêt en mots comparables : mots-outils retirés, abréviations développées,
/// pluriels et zéros initiaux rabotés. Absorbe les approximations de la source, qui n'écrit pas
/// toujours les noms comme le GTFS (« Champs de Mars » et « Champ de Mars » donnent tous deux
/// `["champ", "mar"]`).
pub fn stop_name_tokens(name: &str) -> Arc<[String]> {
    if name.len() > MEMOIZED_NAME_LENGTH { compute_tokens(name) } else { TOKENS.get(name, compute_tokens) }
}

fn compute_tokens(name: &str) -> Arc<[String]> {
    let normalized = normalize_stop_name(name);
    let words: Vec<&str> = normalized.split(' ').collect();
    merge_initials(&words)
        .iter()
        .filter(|word| !word.is_empty() && !FILLER_WORDS.contains(&word.as_str()))
        .map(|word| stem(unpad_number(expand_abbreviation(word))).to_owned())
        .collect()
}

/// Recolle les initiales que la ponctuation a détachées : la source et le GTFS n'écrivent pas le même
/// sigle de la même façon (« J.F. Kennedy » pour « JF Kennedy », « Z.A. La Maine » pour « ZA La
/// Maine »), et sans cela le nom compte un mot de plus que le libellé — il ne s'y retrouve donc jamais.
/// Seules les suites d'AU MOINS deux lettres isolées sont fusionnées : une lettre seule est le plus
/// souvent un mot-outil (« rue de l'Hôtel de Ville ») ou une initiale de prénom, que le GTFS écrit
/// lui aussi détachée.
fn merge_initials(words: &[&str]) -> Vec<String> {
    let is_initial = |word: &&&str| word.len() == 1 && word.as_bytes()[0].is_ascii_lowercase();
    let mut merged = Vec::with_capacity(words.len());
    let mut index = 0;
    while index < words.len() {
        let run = words[index..].iter().take_while(is_initial).count();
        let length = if run >= 2 { run } else { 1 };
        merged.push(words[index..index + length].concat());
        index += length;
    }
    merged
}

/// Clé de rapprochement tolérant d'un nom d'arrêt. Vide si le nom ne porte aucun mot discriminant.
pub fn stop_name_key(name: &str) -> String {
    stop_name_tokens(name).join(" ")
}

/// Rabote les marques de pluriel : « champs » → « champ ». Les mots courts sont laissés intacts.
fn stem(word: &str) -> &str {
    if word.len() > 3 { word.strip_suffix(['s', 'x']).unwrap_or(word) } else { word }
}

/// Rabote les zéros initiaux d'un nombre : l'info trafic reprend parfois le code interne de l'arrêt
/// plutôt que son libellé (« 08-Mai » pour « Rue du 8-Mai »). Sans cela, les mots « 08 » et « 8 »,
/// trop courts pour la tolérance d'une faute, ne se rapprochent jamais.
fn unpad_number(word: &str) -> &str {
    if !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_digit()) {
        let unpadded = word.trim_start_matches('0');
        if unpadded.is_empty() { "0" } else { unpadded }
    } else {
        word
    }
}

/// Rapproche un nom court d'un libellé plus long (tous deux normalisés). Vrai si `name` apparaît comme
/// une sous-séquence contiguë de mots de `within` — gère les libellés abrégés de l'info trafic
/// (« Piscine » → « Piscine de Bihorel », « Michelet » → « Collège Michelet ») et le rapprochement d'une
/// destination citée avec le terminus d'une ligne. La comparaison porte sur les tokens
/// (`stop_name_tokens`), à une faute de frappe près par mot : l'appel se fait dans un contexte
/// restreint (les arrêts d'une ligne, les terminus d'une ligne), où le risque de confusion est faible.
///
/// Le rapprochement est volontairement à SENS UNIQUE : un nom plus précis que le libellé ne matche pas.
/// Les mots en trop désignent presque toujours un autre lieu — « Pôle Multimodal-Cotoni » n'est pas
/// l'arrêt « Pôle Multimodal ».
pub fn stop_name_matches(name: &str, within: &str) -> bool {
    name == within || index_of_run(&stop_name_tokens(name), &stop_name_tokens(within)).is_some()
}

/// Position, en mots, de la première mention d'un nom d'arrêt dans un texte libre — `None` s'il n'y
/// figure pas. Même rapprochement que [`stop_name_matches`], le texte tenant lieu de libellé : c'est ce
/// qui permet de dire, de deux arrêts cités, lequel l'est en premier.
pub fn stop_name_position(name: &str, text: &str) -> Option<usize> {
    index_of_run(&stop_name_tokens(name), &stop_name_tokens(text))
}

/// Position de la première occurrence de `needle`, suite contiguë de mots, dans `haystack`.
fn index_of_run(needle: &[String], haystack: &[String]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|run| run.iter().zip(needle).all(|(a, b)| token_matches(a, b)))
}

/// Longueur à partir de laquelle un mot tolère deux fautes plutôt qu'une.
const LONG_WORD_LENGTH: usize = 9;

/// Vrai si deux mots sont identiques, ou à une faute près. La tolérance est réservée aux mots assez
/// longs : sur les courts, une faute d'écart confond des noms bel et bien distincts. Les mots vraiment
/// longs en tolèrent deux — la source écrit parfois un nom de travers (« Sente d'Houppeville » pour
/// « Sente d'Houdeville ») — sans qu'aucun couple d'arrêts du réseau ne s'y confonde.
fn token_matches(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.len() < 5 && b.len() < 5 {
        return false;
    }
    within_edits(a.as_bytes(), b.as_bytes(), if a.len().min(b.len()) >= LONG_WORD_LENGTH { 2 } else { 1 })
}

/// Vrai si au plus `max` insertions, suppressions ou substitutions suffisent à passer de `a` à `b`.
fn within_edits(a: &[u8], b: &[u8], max: usize) -> bool {
    if a.len().abs_diff(b.len()) > max {
        return false;
    }

    // Levenshtein ligne à ligne, abandonné dès qu'une ligne entière dépasse le seuil.
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (row, byte) in a.iter().enumerate() {
        current[0] = row + 1;
        let mut best = row + 1;
        for (column, other) in b.iter().enumerate() {
            let distance =
                (previous[column + 1] + 1).min(current[column] + 1).min(previous[column] + usize::from(byte != other));
            current[column + 1] = distance;
            best = best.min(distance);
        }
        if best > max {
            return false;
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous[b.len()] <= max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_matched_despite_the_spelling() {
        assert_eq!(&*normalize_stop_name("  Hôtel de Ville – Sotteville "), "hotel de ville sotteville");
        assert_eq!(&*stop_name_tokens("Champs de Mars"), ["champ", "mar"]);
        assert_eq!(&*stop_name_tokens("J.F. Kennedy"), ["jf", "kennedy"]);
        assert_eq!(&*stop_name_tokens("08-Mai"), ["8", "mai"]);
        assert!(stop_name_matches("Piscine", "Piscine de Bihorel"));
        assert!(!stop_name_matches("Pôle Multimodal-Cotoni", "Pôle Multimodal"));
        assert!(stop_name_matches("Sente d'Houppeville", "Sente d'Houdeville"));
        assert_eq!(stop_name_position("Théâtre des Arts", "ascenseur THEATRE DES ARTS vers Boulingrin"), Some(1));
    }
}
