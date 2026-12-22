//! L'impact d'une info trafic : les entités qu'elle touche, leur forme canonique et leur empreinte.

use gtfsrt_common::gtfs_rt::EntitySelector;
use rustc_hash::FxHashSet;

use super::model::ImpactEntity;
use crate::gtfs_rt::static_gtfs::StaticGtfs;
use crate::utils::collections::Set;

/// Les entités qu'une alerte du flux touche (`informed_entity`), telles qu'un impact les désigne. Un champ
/// vide ou absent vaut `None`.
pub fn informed_entities(entities: &[EntitySelector]) -> Vec<ImpactEntity> {
    let filled = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
    let entities = entities.iter().map(|entity| ImpactEntity {
        agency_id: filled(&entity.agency_id),
        route_id: filled(&entity.route_id),
        direction_id: entity.direction_id.map(i64::from),
        stop_id: filled(&entity.stop_id),
    });
    entities.collect()
}

/// L'inverse d'[`informed_entities`] : ce qui s'en publie.
pub fn entity_selector(entity: &ImpactEntity) -> EntitySelector {
    EntitySelector {
        agency_id: entity.agency_id.clone(),
        route_id: entity.route_id.clone(),
        direction_id: entity.direction_id.map(|direction_id| direction_id as u32),
        stop_id: entity.stop_id.clone(),
        ..Default::default()
    }
}

/// Un impact sous sa forme canonique : une ligne citée dans tous ses sens — le flux en fait une entité
/// par sens — n'en fait plus qu'une, sans sens, ce qui veut dire la même chose en GTFS-RT. Les doublons
/// disparaissent. Une ligne que le GTFS ne connaît pas reste telle quelle.
pub fn canonical_impact(entities: &[ImpactEntity], gtfs: &StaticGtfs) -> Vec<ImpactEntity> {
    let covers_all = |entity: &ImpactEntity| {
        let Some(route_id) = entity.route_id.as_deref().filter(|_| entity.stop_id.is_none()) else { return false };
        let same_line = |other: &&ImpactEntity| {
            other.stop_id.is_none() && other.agency_id == entity.agency_id && other.route_id == entity.route_id
        };
        let cited: FxHashSet<Option<i64>> = entities.iter().filter(same_line).map(|other| other.direction_id).collect();
        let directions = gtfs.route_directions.get(route_id).map_or(&[][..], Vec::as_slice);
        cited.contains(&None)
            || (!directions.is_empty()
                && directions.iter().all(|direction| cited.contains(&Some(direction.direction_id))))
    };

    let collapsed: Set<ImpactEntity> = entities
        .iter()
        .map(|entity| {
            let direction_id = if covers_all(entity) { None } else { entity.direction_id };
            ImpactEntity { direction_id, ..entity.clone() }
        })
        .collect();
    collapsed.into_iter().collect()
}

/// L'empreinte d'un impact : ses entités ramenées à leurs quatre champs, sans doublon, dans un ordre
/// fixe. Deux impacts qui désignent la même chose ont la même empreinte, quel que soit leur ordre. Des
/// empreintes sont en base : leur forme ne doit pas bouger.
pub fn impact_key(entities: &[ImpactEntity]) -> String {
    let filled = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
    let keys: FxHashSet<String> = entities
        .iter()
        .map(|entity| {
            let ImpactEntity { agency_id, route_id, direction_id, stop_id } = entity;
            serde_json::json!([filled(agency_id), filled(route_id), direction_id, filled(stop_id)]).to_string()
        })
        .collect();
    let mut keys: Vec<String> = keys.into_iter().collect();
    keys.sort();
    serde_json::to_string(&keys).unwrap_or_default()
}
