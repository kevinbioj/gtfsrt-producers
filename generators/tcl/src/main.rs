mod gtfs;
mod pysae;
mod realtime;
mod siri;
mod tcl;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use gtfsrt_common::{
    feed::{Kind, Published, Section},
    http,
    runtime::{self, env_var, listen, now, rest},
    server::{Dating, OCTET_STREAM, Options, router},
};
use tokio::time::Instant;

use crate::{pysae::Pysae, realtime::Realtime, siri::SiriClient, tcl::TclGtfs};

const DEFAULT_STATIC_GTFS_URL: &str = "https://gtfs.bus-tracker.fr/069-tcl.zip";
const GTFS_INTERVAL: Duration = Duration::from_secs(5 * 60);
const SIRI_INTERVAL: Duration = Duration::from_secs(20);
const PYSAE_INTERVAL: Duration = Duration::from_secs(10);
const SERVICE_ALERTS_INTERVAL: Duration = Duration::from_secs(60);

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------. ,--------.,-----.,--.
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' '--.  .--'  .--./|  |
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |       |  |  |  |    |  |
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |       |  |  '  '--'\|  '--.
 `------' `--'   `--'   `-----'       `--' '--'  `--'       `--'   `-----'`-----'";

const FEEDS: Options = Options {
    kinds: &[Kind::TripUpdates, Kind::VehiclePositions, Kind::ServiceAlerts],
    protobuf_type: OCTET_STREAM,
    dating: Dating::Conditional,
};

fn main() -> Result<()> {
    runtime::run(BANNER, produce())
}

async fn produce() -> Result<()> {
    let credentials = env_var("API_CREDENTIALS").context("Environment variable 'API_CREDENTIALS' must be set")?;
    let static_gtfs_url = env_var("STATIC_GTFS_URL").unwrap_or_else(|| DEFAULT_STATIC_GTFS_URL.to_owned());

    let client = http::client()?;
    let app = Arc::new(App {
        siri: SiriClient::new(client.clone(), &credentials)?,
        siri_realtime: Mutex::default(),
        pysae: Pysae::new(client.clone()),
        service_alerts: Mutex::default(),
        tcl_gtfs: TclGtfs::new(client, static_gtfs_url),
        feeds: Arc::default(),
    });
    app.publish();

    tokio::spawn(repeat_every(SIRI_INTERVAL, "SIRI Lite realtime", app.clone(), App::refresh_siri));
    // The other sources get translated with the GTFS: it comes first, and the feeds are only served once complete
    repeat_every(GTFS_INTERVAL, "static GTFS", app.clone(), App::refresh_gtfs).await;
    tokio::spawn(repeat_every(SERVICE_ALERTS_INTERVAL, "service alerts", app.clone(), App::refresh_service_alerts));
    repeat_every(PYSAE_INTERVAL, "Pysae realtime", app.clone(), App::refresh_pysae).await;

    axum::serve(listen().await?, router(app.feeds.clone(), FEEDS)).await?;
    Ok(())
}

/// Runs `task`, then again every `interval` in the background, without ever overlapping: a run that takes too long is
/// followed by a pause of a quarter of the interval, to spare the source. A failure, panics included, is reported and does
/// not prevent the next runs. Resolves after the first run.
async fn repeat_every<F>(interval: Duration, name: &'static str, app: Arc<App>, task: fn(Arc<App>) -> F)
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let run = async move |app: Arc<App>| {
        let started_at = Instant::now();
        if let Err(error) = tokio::spawn(task(app)).await.map_err(Into::into).flatten() {
            eprintln!("✘ Unable to update {name}, keeping the previous state: {error:#}");
        }
        interval.saturating_sub(started_at.elapsed()).max(interval / 4)
    };

    let mut pause = run(app.clone()).await;
    tokio::spawn(async move {
        loop {
            rest(pause).await;
            pause = run(app.clone()).await;
        }
    });
}

pub struct App {
    siri: SiriClient,
    siri_realtime: Mutex<Realtime>,
    pysae: Pysae,
    service_alerts: Mutex<Section>,
    tcl_gtfs: TclGtfs,
    feeds: Arc<Published>,
}

impl App {
    async fn refresh_gtfs(self: Arc<Self>) -> Result<()> {
        self.pysae.refresh_gtfs().await;
        self.tcl_gtfs.refresh(self.pysae.tcl_line_names()).await
    }

    async fn refresh_siri(self: Arc<Self>) -> Result<()> {
        let batch = siri::realtime::fetch_batch(&self.siri).await?;
        batch.apply(&mut self.siri_realtime.lock().unwrap(), now());
        self.publish();
        Ok(())
    }

    async fn refresh_pysae(self: Arc<Self>) -> Result<()> {
        if let Some(gtfs) = self.tcl_gtfs.current() {
            self.pysae.refresh_realtime(&gtfs).await;
        }
        self.publish();
        Ok(())
    }

    async fn refresh_service_alerts(self: Arc<Self>) -> Result<()> {
        let Some(gtfs) = self.tcl_gtfs.current() else {
            return Ok(());
        };
        let alerts = siri::alerts::fetch_alerts(&self.siri, &gtfs).await?;
        *self.service_alerts.lock().unwrap() = alerts;
        self.publish();
        Ok(())
    }

    fn publish(&self) {
        let now = now();
        let mut siri_realtime = self.siri_realtime.lock().unwrap();
        siri_realtime.drop_expired(now);
        // Pysae prevails: SIRI Lite only has the schedule of the lines it tracks
        let [trip_updates, vehicle_positions] =
            self.pysae.with_realtime(|pysae| realtime::overlay(&siri_realtime, &pysae, now));
        let service_alerts = self.service_alerts.lock().unwrap().dated(now);
        self.feeds.set_all([
            (Kind::TripUpdates, trip_updates),
            (Kind::VehiclePositions, vehicle_positions),
            (Kind::ServiceAlerts, service_alerts),
        ]);
    }
}
