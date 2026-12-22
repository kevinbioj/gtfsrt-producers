use std::sync::LazyLock;

use regex::{Captures, Regex};

/// Ce dont le contenu n'est pas du texte : il part avec la balise, et non à sa place.
const OPAQUE: [&str; 2] = ["script", "style"];

/// Les éléments qui, en texte brut, se détachent de ce qui les entoure par une ligne vide. Les autres
/// — `<span>`, `<strong>`… — se fondent dans la phrase qui les porte.
const TEXT_BLOCKS: [&str; 14] =
    ["p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "table", "tr", "figure", "blockquote"];

/// Une balise, ouvrante ou fermante, ses attributs compris — guillemets respectés.
static TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<(/?)([a-zA-Z][a-zA-Z0-9]*)((?:[^>"']|"[^"]*"|'[^']*')*)>"#).unwrap());

static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)(?:^|\s)href\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

static ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(?:#[xX]([0-9a-fA-F]+)|#([0-9]+)|([a-zA-Z]+));").unwrap());

struct Link {
    href: Option<String>,
    text: String,
}

#[derive(Default)]
struct Writer {
    out: String,
    /// Les sauts de ligne que la balise précédente réclame, écrits seulement si du texte suit.
    pending_breaks: usize,
    /// Une puce ouverte qui attend son texte.
    pending_bullet: bool,
    /// Le lien en cours, dont le texte est retenu jusqu'à sa fermeture.
    link: Option<Link>,
}

impl Writer {
    fn request_breaks(&mut self, count: usize) {
        // Une puce encore vide ne se laisse pas repousser : son texte lui revient, fût-il dans un bloc.
        if !self.pending_bullet {
            self.pending_breaks = self.pending_breaks.max(count);
        }
    }

    fn write(&mut self, text: &str) {
        if let Some(link) = &mut self.link {
            link.text.push_str(text);
            return;
        }

        let detached = self.pending_breaks > 0 || self.pending_bullet;
        let content = if detached { text.trim_start_matches(is_space) } else { text };
        if content.is_empty() {
            return;
        }

        if !self.out.is_empty() {
            self.out.extend(std::iter::repeat_n('\n', self.pending_breaks));
        }
        if self.pending_bullet {
            self.out.push_str("• ");
        }
        self.out.push_str(content);
        self.pending_breaks = 0;
        self.pending_bullet = false;
    }

    fn write_html(&mut self, html: &str) {
        self.write(&collapse_spaces(&decode_entities(html)));
    }

    fn close_link(&mut self) {
        let Some(Link { href, text }) = self.link.take() else { return };
        let label = trim(&text);
        match href.as_deref() {
            None | Some("") => self.write(label),
            Some(href) if label.is_empty() || label == href => self.write(href),
            Some(href) => self.write(&format!("{label} ({href})")),
        }
    }
}

/// Le HTML d'une info trafic, ramené à du texte brut : c'est ce que la spécification GTFS-RT attend
/// d'une `description_text`, sans balise ni image.
///
/// La structure se lit encore, en lignes : un paragraphe se détache par une ligne vide, une puce par
/// un « • » en tête de ligne, les puces d'une même liste se suivant sans ligne vide. Les images
/// sautent.
///
/// Un lien garde son adresse, entre parenthèses derrière son texte : « Plus d'infos ICI » n'a de sens
/// qu'avec.
pub fn html_to_text(raw: &str) -> String {
    let mut writer = Writer::default();
    // Profondeur dans les `<li>` : un bloc qui s'y trouve ne va qu'à la ligne.
    let mut item_depth = 0usize;
    let mut skipping: Option<String> = None;
    let mut cursor = 0;

    for captures in TAG.captures_iter(raw) {
        let tag = captures.get_match();
        let closing = !captures[1].is_empty();
        let name = captures[2].to_ascii_lowercase();

        let text = &raw[cursor..tag.start()];
        cursor = tag.end();

        if let Some(skipped) = &skipping {
            if closing && name == *skipped {
                skipping = None;
            }
            continue;
        }
        writer.write_html(text);

        match name.as_str() {
            opaque if OPAQUE.contains(&opaque) => {
                if !closing {
                    skipping = Some(name);
                }
            }
            "a" if closing => writer.close_link(),
            "a" => writer.link = Some(Link { href: href_of(&captures[3]), text: String::new() }),
            "li" if !closing => {
                writer.request_breaks(1);
                writer.pending_bullet = true;
                item_depth += 1;
            }
            "li" if item_depth > 0 => {
                item_depth -= 1;
                writer.pending_bullet = false;
            }
            "br" => writer.request_breaks(1),
            "hr" => writer.request_breaks(2),
            "td" | "th" if closing => writer.write(" "),
            block if TEXT_BLOCKS.contains(&block) => writer.request_breaks(if item_depth > 0 { 1 } else { 2 }),
            _ => {}
        }
    }

    if skipping.is_none() {
        writer.write_html(&raw[cursor..]);
    }
    // Un lien jamais refermé rend son texte, sans son adresse.
    if let Some(link) = writer.link.take() {
        writer.write(&link.text);
    }

    tidy_lines(&writer.out)
}

/// Rogne chaque ligne, et ne laisse jamais plus d'une ligne vide d'affilée.
fn tidy_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut breaks = 0;
    for line in text.split('\n').map(trim) {
        if !line.is_empty() {
            if !out.is_empty() {
                out.extend(std::iter::repeat_n('\n', breaks.min(2)));
            }
            out.push_str(line);
            breaks = 0;
        }
        breaks += 1;
    }
    out
}

fn href_of(attributes: &str) -> Option<String> {
    let captures = HREF.captures(attributes)?;
    let value = captures.get(1).or_else(|| captures.get(2))?;
    Some(decode_entities(value.as_str()))
}

/// Les entités d'une valeur d'attribut ou d'un texte, décodées en une seule passe — qu'un `&amp;lt;`
/// redevienne `&lt;`, et non `<`. Celles que le CMS amont n'écrit pas restent telles quelles.
fn decode_entities(value: &str) -> String {
    ENTITY
        .replace_all(value, |captures: &Captures| {
            let decoded = if let Some(hexadecimal) = captures.get(1) {
                decode_code_point(hexadecimal.as_str(), 16)
            } else if let Some(decimal) = captures.get(2) {
                decode_code_point(decimal.as_str(), 10)
            } else {
                match captures[3].to_ascii_lowercase().as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ => None,
                }
            };
            decoded.map_or_else(|| captures[0].to_owned(), String::from)
        })
        .into_owned()
}

fn decode_code_point(digits: &str, radix: u32) -> Option<char> {
    let code = u32::from_str_radix(digits, radix).ok().filter(|code| *code <= 0x10ffff)?;
    // Un demi-codet isolé n'a pas de représentation en UTF-8.
    Some(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER))
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for character in text.chars() {
        let space = is_space(character);
        if !space {
            out.push(character);
        } else if !in_space {
            out.push(' ');
        }
        in_space = space;
    }
    out
}

fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Les CMS glissent parfois un BOM au milieu d'un texte : il compte comme une espace.
fn is_space(character: char) -> bool {
    character.is_whitespace() || character == '\u{feff}'
}

#[cfg(test)]
mod tests {
    use super::html_to_text;

    #[test]
    fn converts_structure_to_lines() {
        for (html, expected) in [
            ("", ""),
            ("Texte  brut\n", "Texte brut"),
            ("<p>Un</p><p>Deux<br/>Trois</p>", "Un\n\nDeux\nTrois"),
            ("<p>Arrêts :</p><ul><li><p>A</p></li><li>B</li></ul><p>Fin</p>", "Arrêts :\n\n• A\n• B\n\nFin"),
            ("<ul><li></li></ul>Suite", "Suite"),
            ("<table><tr><td>A</td><td>B</td></tr></table>", "A B"),
            ("a<style>p > b { }</style>b<script>x</script>", "ab"),
            ("<img alt=\"a > b\" src='x'>ok", "ok"),
        ] {
            assert_eq!(html_to_text(html), expected, "{html}");
        }
    }

    #[test]
    fn keeps_link_addresses() {
        for (html, expected) in [
            ("Infos <a href=\"https://x.fr/?a=1&amp;b=2\"><b>ICI</b></a>.", "Infos ICI (https://x.fr/?a=1&b=2)."),
            ("<a href='https://x.fr'>https://x.fr</a>", "https://x.fr"),
            ("<a href='https://x.fr'><img></a>", "https://x.fr"),
            ("<a name=x>ancre</a>", "ancre"),
            ("<a href='https://x.fr'>ouvert", "ouvert"),
        ] {
            assert_eq!(html_to_text(html), expected, "{html}");
        }
    }

    #[test]
    fn decodes_entities_once() {
        assert_eq!(
            html_to_text("&amp;lt; &#233;&#xE9; l&apos;été&nbsp;! &eacute; &#99999999999;"),
            "&lt; éé l'été ! &eacute; &#99999999999;"
        );
    }
}
