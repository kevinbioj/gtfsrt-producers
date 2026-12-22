//! L'interface elle-même : ses fichiers, et sa page.
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use gtfsrt_common::runtime::env_var;
use jiff::Timestamp;
use regex::{NoExpand, Regex};

use crate::config::ADMIN_UI_DIR;
use crate::{App, Host, Logo};

/// Le dossier de l'interface.
fn folder() -> PathBuf {
    env_var("ADMIN_UI_DIR").unwrap_or_else(|| ADMIN_UI_DIR.to_owned()).into()
}

/// La page, pour toute adresse que rien d'autre ne sert : c'est l'interface qui route. Elle se relit à
/// chaque demande : un build peut arriver pendant que le serveur tourne, et ses fichiers changent de nom.
pub async fn page<H: Host>(State(app): State<Arc<App<H>>>, uri: Uri) -> Response {
    let name = app.producer().disruptions().settings.name;
    render(name, &uri)
}

fn render(name: &str, uri: &Uri) -> Response {
    static BASE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<base href="[^"]*"\s*/?>"#).expect("motif valide"));
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new("<title>[^<]*</title>").expect("motif valide"));
    let Ok(page) = fs::read_to_string(folder().join("index.html")) else {
        let message = "Interface absente : la construire avec « pnpm build:web » dans crates/disruptions.";
        return (StatusCode::SERVICE_UNAVAILABLE, message).into_response();
    };
    let base = format!(r#"<base href="{}" />"#, relative_root(uri.path()));
    let title = format!("<title>GTFS-RT {name}</title>");
    let page = BASE.replace(&page, NoExpand(&base));
    Html(TITLE.replace(&page, NoExpand(&title)).into_owned()).into_response()
}

/// Le logo du réseau.
pub async fn logo<H: Host>(State(app): State<Arc<App<H>>>) -> Response {
    let logo = app.producer().disruptions().settings.logo;
    match logo {
        Logo::Url(url) => Redirect::temporary(url).into_response(),
        Logo::Image { media_type, content } => ([(header::CONTENT_TYPE, media_type)], content).into_response(),
    }
}

/// La racine de l'interface, relative à l'adresse de la page : « ./ » pour /admin/, « ../ » pour
/// /admin/modifications/12. Relative, elle suit d'elle-même le préfixe d'un proxy — /gtfs-rt/tcar/admin
/// —, que le producteur ne voit pas : il ne reçoit que /admin.
fn relative_root(path: &str) -> String {
    let rest = path.strip_prefix("/admin").unwrap_or(path);
    match rest.matches('/').count() {
        0 => "admin/".into(),
        1 => "./".into(),
        depth => "../".repeat(depth - 1),
    }
}

/// Un fichier de l'interface ; à défaut, sa page.
pub async fn asset<H: Host>(State(app): State<Arc<App<H>>>, UrlPath(path): UrlPath<String>, uri: Uri) -> Response {
    let is_plain = path.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.contains('\\'));
    let file = folder().join("assets").join(&path);
    let content = if is_plain { fs::read(&file).ok() } else { None };
    let Some(content) = content else { return page(State(app), uri).await };

    let modified = fs::metadata(&file).and_then(|metadata| metadata.modified()).ok();
    let modified = modified.and_then(|time| Timestamp::try_from(time).ok()).unwrap_or_default();
    let headers = [
        (header::CONTENT_TYPE, media_type(&path).to_owned()),
        (header::LAST_MODIFIED, modified.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string()),
    ];
    (headers, content).into_response()
}

fn media_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map_or("", |(_, extension)| extension) {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "json" | "map" => "application/json",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_finds_its_root_behind_any_proxy_prefix() {
        assert_eq!(relative_root("/admin"), "admin/");
        assert_eq!(relative_root("/admin/"), "./");
        assert_eq!(relative_root("/admin/modifications"), "./");
        assert_eq!(relative_root("/admin/modifications/12"), "../");
    }
}
