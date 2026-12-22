//! Keeps the static GTFS of TCL up to date.
//!
//! The realtime data of Pysae gets translated to its trips and stops, and the service alerts cite its routes. The trips
//! and vehicles of SIRI Lite already refer to it.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use gtfsrt_common::{
    gtfs::{self, Archive},
    runtime::compute,
};
use reqwest::Client;

use crate::gtfs::Gtfs;

pub struct TclGtfs {
    client: Client,
    url: String,
    /// `None` as long as no load succeeded.
    loaded: Mutex<Option<Loaded>>,
}

struct Loaded {
    gtfs: Arc<Gtfs>,
    signature: Option<String>,
    line_names: BTreeSet<String>,
}

impl TclGtfs {
    pub fn new(client: Client, url: String) -> Self {
        Self { client, url, loaded: Mutex::default() }
    }

    pub fn current(&self) -> Option<Arc<Gtfs>> {
        self.loaded.lock().unwrap().as_ref().map(|loaded| loaded.gtfs.clone())
    }

    /// Reloads the GTFS if its published version changed, or if `line_names`, the names of the lines whose trips are
    /// needed, did.
    pub async fn refresh(&self, line_names: BTreeSet<String>) -> Result<()> {
        let loaded_signature = {
            let loaded = self.loaded.lock().unwrap();
            loaded.as_ref().filter(|loaded| loaded.line_names == line_names).map(|loaded| loaded.signature.clone())
        };
        if let Some(loaded_signature) = loaded_signature {
            let published = gtfs::fetch_signature(&self.client, &self.url).await?;
            if published.is_none() || published == loaded_signature {
                return Ok(());
            }
        }

        let (archive, signature) = gtfs::download(&self.client, &self.url).await?;
        let import = move || {
            let gtfs = Gtfs::import(Archive::from_file(archive)?, |route| line_names.contains(&*route.name))?;
            Ok((gtfs, line_names))
        };
        let (gtfs, line_names) = compute(import).await.context("Unable to load the TCL GTFS")?;

        println!("✓ TCL GTFS: loaded {} routes and {} trips.", gtfs.routes.len(), gtfs.trips.len());
        *self.loaded.lock().unwrap() = Some(Loaded { gtfs: Arc::new(gtfs), signature, line_names });
        Ok(())
    }
}
