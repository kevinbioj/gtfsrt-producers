use std::sync::LazyLock;

use regex::Regex;

/// Les éléments qu'on laisse passer, et ce qu'ils deviennent. Le reste est DÉBALLÉ — la balise saute,
/// son contenu reste : un `<div>` ou un `<span class="h3">` n'apporte rien qu'on sache rendre ici, mais
/// le texte qu'il entoure, si.
///
/// `<b>` et `<i>` sont normalisés en `<strong>` et `<em>` : le flux amont mélange les deux écritures
/// pour le même effet, et la feuille de style n'a pas à connaître les deux.
fn allowed(name: &str) -> Option<&'static str> {
    Some(match name {
        "p" => "p",
        "br" => "br",
        "hr" => "hr",
        "ul" => "ul",
        "ol" => "ol",
        "li" => "li",
        "table" => "table",
        "thead" => "thead",
        "tbody" => "tbody",
        "tr" => "tr",
        "td" => "td",
        "th" => "th",
        "strong" | "b" => "strong",
        "em" | "i" => "em",
        "img" => "img",
        _ => return None,
    })
}

/// Les éléments sans contenu : ils ne s'ouvrent ni ne se ferment, ils sont.
const VOID: &[&str] = &["br", "hr", "img"];

/// Les éléments que le HTML dispense de fermeture : l'ouverture du suivant ferme le précédent. Sans
/// cette règle, un `<li>un<li>deux</ul>` — écriture licite, et le CMS amont s'en autorise — donnerait
/// des listes emboîtées les unes dans les autres.
fn sibling_closes(element: &str) -> &'static [&'static str] {
    match element {
        "p" => &["p"],
        "li" => &["li"],
        "tr" => &["tr"],
        "td" | "th" => &["td", "th"],
        _ => &[],
    }
}

/// Ce dont le contenu n'est pas du texte : il part avec la balise, et non à sa place.
const OPAQUE: &[&str] = &["script", "style"];

/// Les éléments qui, en texte brut, se détachent de ce qui les entoure par une ligne vide. Les autres
/// — `<span>`, `<strong>`… — se fondent dans la phrase qui les porte.
const TEXT_BLOCKS: &[&str] =
    &["p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "table", "tr", "figure", "blockquote"];

/// Une balise, ouvrante ou fermante, ses attributs compris — guillemets respectés.
static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<(/?)([a-zA-Z][a-zA-Z0-9]*)((?:[^>"']|"[^"]*"|'[^']*')*)>"#).expect("expression valide")
});
static BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\u{feff}]+").expect("expression valide"));
static BLANK_LINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").expect("expression valide"));

/// Une balise du texte, et ce qui la précède depuis la dernière.
struct Tag<'a> {
    before: &'a str,
    closing: bool,
    name: String,
    attributes: &'a str,
}

/// Les balises du texte dans l'ordre, celles des éléments opaques et leur contenu en moins, puis ce qui
/// suit la dernière.
fn walk<'a>(raw: &'a str, mut visit: impl FnMut(Tag<'a>)) -> &'a str {
    let mut skipping: Option<String> = None;
    let mut before = "";
    let mut cursor = 0;

    for captures in TAG.captures_iter(raw) {
        let tag = captures.get_match();
        let closing = !captures[1].is_empty();
        let name = captures[2].to_ascii_lowercase();
        let text = &raw[cursor..tag.start()];
        cursor = tag.end();

        if let Some(opaque) = &skipping {
            if closing && name == *opaque {
                skipping = None;
            }
            continue;
        }
        if OPAQUE.contains(&name.as_str()) {
            before = text;
            if !closing {
                skipping = Some(name.clone());
            }
            visit(Tag { before, closing, name, attributes: "" });
            continue;
        }

        let attributes = captures.get(3).map_or("", |attributes| attributes.as_str());
        before = text;
        visit(Tag { before, closing, name, attributes });
    }

    let _ = before;
    if skipping.is_none() { &raw[cursor..] } else { "" }
}

/// Le HTML d'une info trafic, ramené à ce qu'on accepte d'afficher.
///
/// Le flux amont porte le texte des perturbations tel que le CMS de l'exploitant l'a saisi : des
/// listes, des mises en gras, des tableaux, et les plans de déviation en image. L'échapper le rendrait
/// illisible — on lirait les balises — et l'injecter tel quel reviendrait à laisser un tiers écrire du
/// HTML dans une page d'administration. D'où cette troisième voie : on garde la structure, on jette
/// tout le reste.
///
/// Aucun attribut ne survit, à deux exceptions près : le `src` d'une image, s'il est en `https:`, et
/// son `alt`. Les dimensions qu'il portait sautent avec les autres — c'est la feuille de style qui
/// décide de la largeur, un plan de sept cents pixels n'ayant rien à faire dans un panneau qui en fait
/// quatre cents.
///
/// Les balises sont refermées dans l'ordre : une fermeture orpheline est ignorée, et ce qui reste
/// ouvert à la fin est fermé. Le navigateur s'en arrangerait, mais pas forcément comme on l'espère.
pub fn sanitize_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    // Les éléments ouverts, du plus ancien au plus récent.
    let mut open: Vec<&'static str> = Vec::new();

    let rest = walk(raw, |Tag { before, closing, name, attributes }| {
        out.push_str(&escape_text(before));

        // Une balise qu'on ne rend pas est simplement retirée : son contenu, lui, a déjà été écrit ou le
        // sera au tour suivant.
        let Some(element) = allowed(&name) else { return };

        if VOID.contains(&element) {
            if !closing {
                out.push_str(&if element == "img" { image(attributes) } else { format!("<{element}>") });
            }
            return;
        }

        if !closing {
            while let Some(last) = open.pop_if(|last| sibling_closes(element).contains(last)) {
                out.push_str(&format!("</{last}>"));
            }
            open.push(element);
            out.push_str(&format!("<{element}>"));
            return;
        }

        // Une fermeture qui n'a rien ouvert ne ferme rien. Sinon on referme tout ce qui traîne au-dessus
        // de son ouverture : c'est ce que le document voulait dire, à son imbrication près.
        let Some(depth) = open.iter().rposition(|opened| *opened == element) else { return };
        for element in open.drain(depth..).rev() {
            out.push_str(&format!("</{element}>"));
        }
    });

    out.push_str(&escape_text(rest));
    for element in open.iter().rev() {
        out.push_str(&format!("</{element}>"));
    }
    out
}

/// Le texte brut en train de s'écrire (cf. [`html_to_text`]).
#[derive(Default)]
struct TextWriter {
    out: String,
    /// Les sauts de ligne que la balise précédente réclame, écrits seulement si du texte suit.
    pending_breaks: usize,
    /// Une puce ouverte qui attend son texte.
    pending_bullet: bool,
    /// Le lien en cours, dont le texte est retenu jusqu'à sa fermeture.
    link: Option<(Option<String>, String)>,
}

impl TextWriter {
    fn request_breaks(&mut self, count: usize) {
        // Une puce encore vide ne se laisse pas repousser : son texte lui revient, fût-il dans un bloc.
        if !self.pending_bullet {
            self.pending_breaks = self.pending_breaks.max(count);
        }
    }

    fn write(&mut self, text: &str) {
        if let Some((_, label)) = &mut self.link {
            label.push_str(text);
            return;
        }
        let content = if self.pending_breaks > 0 || self.pending_bullet { text.trim_start() } else { text };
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

    fn write_html(&mut self, text: &str) {
        self.write(&BLANKS.replace_all(&htmlize::unescape(text), " "));
    }
}

/// Le HTML d'une info trafic, ramené à du texte brut : c'est ce que la spécification GTFS-RT attend
/// d'une `description_text`, sans balise ni image.
///
/// La structure se lit encore, en lignes : un paragraphe se détache par une ligne vide, une puce par
/// un « • » en tête de ligne, les puces d'une même liste se suivant sans ligne vide. Les images
/// sautent — la première trouve sa place dans le champ `image` (cf. `first_image`).
///
/// Un lien vers `file_url` — le document que l'alerte porte déjà dans son `url` — disparaît, texte
/// compris : « Plan » ne dirait plus rien sans le plan, et le plan est ailleurs. Tout autre lien
/// garde son adresse, entre parenthèses derrière son texte : « Plus d'infos ICI » n'a de sens qu'avec.
pub fn html_to_text(raw: &str, file_url: Option<&str>) -> String {
    let mut writer = TextWriter::default();
    // Profondeur dans les `<li>` : un bloc qui s'y trouve ne va qu'à la ligne.
    let mut item_depth = 0usize;

    let rest = walk(raw, |Tag { before, closing, name, attributes }| {
        writer.write_html(before);

        match name.as_str() {
            "a" if !closing => writer.link = Some((attribute_of(attributes, "href"), String::new())),
            "a" => {
                let Some((href, text)) = writer.link.take() else { return };
                let label = text.trim();
                match href.as_deref() {
                    None | Some("") => writer.write(label),
                    href if href == file_url => {}
                    Some(href) if label.is_empty() || label == href => writer.write(href),
                    Some(href) => writer.write(&format!("{label} ({href})")),
                }
            }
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
            "td" | "th" => {
                if closing {
                    writer.write(" ");
                }
            }
            block if TEXT_BLOCKS.contains(&block) => writer.request_breaks(if item_depth > 0 { 1 } else { 2 }),
            _ => {}
        }
    });

    writer.write_html(rest);
    if let Some((_, text)) = writer.link.take() {
        writer.write(&text);
    }

    let lines: Vec<&str> = writer.out.split('\n').map(str::trim).collect();
    collapse_blank_lines(&lines.join("\n"))
}

/// Le texte retaillé, ses lignes vides réduites à une seule d'affilée.
pub fn collapse_blank_lines(text: &str) -> String {
    BLANK_LINES.replace_all(text, "\n\n").trim().to_owned()
}

/// L'adresse de la première image du HTML, en `https:` — la seule qu'un flux GTFS-RT puisse donner :
/// le champ `image` n'en retient qu'une par langue.
pub fn first_image(raw: &str) -> Option<String> {
    TAG.captures_iter(raw).find_map(|captures| {
        if !captures[1].is_empty() || !captures[2].eq_ignore_ascii_case("img") {
            return None;
        }
        attribute_of(&captures[3], "src").filter(|source| is_https(source))
    })
}

// ---

fn is_https(url: &str) -> bool {
    url.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// Une image réduite à ce qu'elle doit dire : où elle est, et ce qu'elle montre.
fn image(attributes: &str) -> String {
    // Rien d'autre que `https:` — ni `data:`, ni `javascript:`, ni une URL relative qui irait chercher
    // dans le service lui-même.
    let Some(source) = attribute_of(attributes, "src").filter(|source| is_https(source)) else {
        return String::new();
    };
    let alt = attribute_of(attributes, "alt").unwrap_or_default();
    format!(r#"<img src="{}" alt="{}">"#, escape_attribute(&source), escape_attribute(&alt))
}

/// La valeur d'un attribut, guillemets simples ou doubles, ou `None` s'il n'y est pas.
fn attribute_of(attributes: &str, name: &str) -> Option<String> {
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:^|\s)(href|src|alt)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).expect("expression valide")
    });
    // Chaque nom se cherche pour lui-même : une valeur peut porter l'allure d'un autre attribut.
    let mut from = 0;
    while let Some(captures) = ATTRIBUTE.captures_at(attributes, from) {
        if captures[1].eq_ignore_ascii_case(name) {
            let value = captures.get(2).or(captures.get(3)).map_or("", |value| value.as_str());
            return Some(htmlize::unescape_attribute(value).into_owned());
        }
        from = captures.get(1).map_or(attributes.len(), |name| name.end());
    }
    None
}

/// Le texte, rendu inoffensif. L'esperluette n'est échappée que lorsqu'elle n'ouvre pas déjà une
/// entité : le flux en écrit peu, mais doubler celles qu'il écrit se lirait « &amp;amp; ».
fn escape_text(text: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&([a-zA-Z#0-9]{1,8};)?").expect("expression valide"));
    ENTITY
        .replace_all(text, |captures: &regex::Captures| match captures.get(1) {
            Some(entity) => format!("&{}", entity.as_str()),
            None => "&amp;".to_owned(),
        })
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attribute(value: &str) -> String {
    value.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizing_keeps_structure_and_drops_the_rest() {
        assert_eq!(sanitize_html("<ul><li>un<li><b>deux</ul>"), "<ul><li>un</li><li><strong>deux</strong></li></ul>");
        assert_eq!(sanitize_html("<script>x</script>a & b &amp; <div>c</div></p>"), "a &amp; b &amp; c");
        assert_eq!(sanitize_html("<img src='javascript:x'>"), "");
        assert_eq!(
            sanitize_html(r#"<IMG width="7" SRC="https://a.fr/p.png" alt="l'été">"#),
            r#"<img src="https://a.fr/p.png" alt="l'été">"#
        );
    }

    #[test]
    fn html_reads_as_lines() {
        let html = "<p>Travaux&nbsp;:</p><ul><li><p>rue A</p></li><li>rue B</li></ul><p><a href='u'>Plan</a> et <a href='v'>ici</a></p>";
        assert_eq!(html_to_text(html, Some("u")), "Travaux :\n\n• rue A\n• rue B\n\net ici (v)");
    }
}
