//! Ce que les relevés et les requêtes se partagent.
use crate::producer::Producer;

pub type App = gtfsrt_disruptions::App<Producer>;
