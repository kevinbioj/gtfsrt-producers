use axum::body::Body;
use axum::http::{Response, header};
use gtfsrt_disruptions::utils::time::{local, today};

/// Un fichier CSV à télécharger. Le point-virgule et la marque d'ordre UTF-8 sont ce qu'attend un
/// tableur réglé en français : les colonnes s'y séparent, les accents s'y lisent. Un champ qui contient
/// un séparateur, un guillemet ou un saut de ligne se met entre guillemets.
pub fn csv_file<R: AsRef<[String]>>(filename: &str, header: &[&str], rows: &[R]) -> Response<Body> {
    let mut csv = String::from("\u{feff}");
    push_row(&mut csv, header.iter().copied());
    for row in rows {
        push_row(&mut csv, row.as_ref().iter().map(String::as_str));
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\""))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(csv))
        .expect("les en-têtes sont valides")
}

fn push_row<'a>(csv: &mut String, fields: impl Iterator<Item = &'a str>) {
    for (index, field) in fields.enumerate() {
        if index > 0 {
            csv.push(';');
        }
        if field.contains([';', '"', '\n', '\r']) {
            csv.push('"');
            csv.push_str(&field.replace('"', "\"\""));
            csv.push('"');
        } else {
            csv.push_str(field);
        }
    }
    csv.push_str("\r\n");
}

/// Une heure du GTFS, en secondes depuis minuit : « 25:10 » au-delà de minuit, comme dans le GTFS.
pub fn gtfs_time(seconds: i64) -> String {
    let minutes = seconds.div_euclid(60);
    format!("{:02}:{:02}", minutes.div_euclid(60), minutes % 60)
}

/// Un instant, en secondes epoch, à l'heure locale du réseau : « 14:03:27 ».
pub fn local_clock(seconds: i64) -> String {
    local(seconds).strftime("%H:%M:%S").to_string()
}

/// La date du jour à l'heure locale du réseau, « 2026-11-30 » : de quoi nommer un export.
pub fn local_day() -> String {
    today().to_string()
}
