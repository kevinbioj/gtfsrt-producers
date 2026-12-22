use rustc_hash::FxHashMap;
use serde::Deserialize;

use crate::http::fetch_json;

/// Une ligne de `/api/networks/:id?withDetails=true`, réduite à ce qu'on en lit.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetworkLine {
    #[serde(default)]
    references: Option<Vec<String>>,
    cartridge_href: Option<String>,
    archived_at: Option<String>,
}

#[derive(Deserialize)]
struct Network {
    #[serde(default)]
    lines: Vec<NetworkLine>,
}

/// Le pictogramme de chaque ligne, d'après Bus Tracker : code de ligne → adresse. D'ici au premier
/// relevé, aucun n'est connu.
#[derive(Default)]
pub struct LineCartridges {
    cartridges: FxHashMap<String, String>,
}

impl LineCartridges {
    /// « TCAR:91 », « TAE:A » : la ligne se retrouve par son code, que Bus Tracker cite en « ASTUCE:Line:91 ».
    pub fn of(&self, route_id: &str) -> Option<&str> {
        let code = route_id.split_once(':').map_or("", |(_, code)| code);
        self.cartridges.get(code).map(String::as_str)
    }
}

/// Relève les pictogrammes, lignes archivées exclues. `None` en cas d'échec : l'appelant garde les
/// précédents.
pub async fn load_line_cartridges(url: &str) -> Option<LineCartridges> {
    println!("➔ Fetching line cartridges.");
    let network: Network = match fetch_json(url).await {
        Ok(network) => network,
        Err(cause) => {
            eprintln!("✘ Failed to update line cartridges! {cause:#}");
            return None;
        }
    };

    let mut cartridges = FxHashMap::default();
    for line in network.lines {
        if line.archived_at.is_some_and(|date| !date.is_empty()) {
            continue;
        }
        let Some(href) = line.cartridge_href.filter(|href| !href.is_empty()) else { continue };
        for reference in line.references.into_iter().flatten() {
            let mut parts = reference.splitn(3, ':').skip(1);
            if let (Some("Line"), Some(code)) = (parts.next(), parts.next().filter(|code| !code.is_empty())) {
                cartridges.insert(code.to_owned(), href.clone());
            }
        }
    }

    println!("✓ Loaded {} line cartridges.", cartridges.len());
    Some(LineCartridges { cartridges })
}
