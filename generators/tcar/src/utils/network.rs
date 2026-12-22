/// Le réseau du producteur : le seul que le feed publie par défaut (cf. `requested_networks`).
pub const HOME_NETWORK: &str = "TCAR";

/// Le réseau d'un identifiant du GTFS — course, ligne ou quai —, qui le porte en préfixe (« TAE:F9 »
/// → « TAE »). C'est lui qui range chaque entité publiée sous son réseau.
pub fn network_of(id: &str) -> &str {
    id.split(':').next().unwrap_or(id)
}

/// Le réseau d'une entité publiée, qui le porte au second rang de son identifiant : « ET:TAE:… » pour
/// un trip update, « VM:TNI:… » pour une position, « TM:TCAR:… » pour une modification.
pub fn entity_network(entity_id: &str) -> &str {
    entity_id.split(':').nth(1).unwrap_or("")
}

/// Ce qui suit le dernier « : » d'un identifiant : « TCAR:91 » → « 91 ».
pub fn local_id(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}
