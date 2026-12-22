//! La gestion des perturbations d'un réseau : infos trafic, déviations, arrêts provisoires, et leur
//! administration.
//!
//! Le générateur garde ses sources et ses flux. Il confie son GTFS et ses infos trafic à [`Disruptions`], qui lui
//! rend les entités à publier et ce qu'il faut retirer de ses trip updates, et implémente [`Host`], par lequel
//! l'administration lui fait republier ce qui vient d'être saisi.
//!
//! Une crate à part, et non une option de `gtfsrt-common` : l'image d'un générateur ne se reconstruit que si une
//! crate qu'il utilise a changé, options comprises (cf. `scripts/images.py`).
pub mod ai;
pub mod config;
pub mod detours;
pub mod gtfs_rt;
mod host;
pub mod network;
pub mod routing;
mod state;
pub mod tasks;
pub mod utils;

pub use host::{App, FeedClock, Host};
pub use state::{ActivePeriod, Disruptions, Logo, Settings};
