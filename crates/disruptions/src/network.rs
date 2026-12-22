//! Le réseau d'un identifiant du GTFS.

/// Comment se lit le réseau d'une course, d'une ligne ou d'un quai. C'est lui qui range chaque entité
/// publiée sous son réseau.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Networks {
    /// L'identifiant le porte en préfixe : « TAE:F9 » → « TAE ».
    #[default]
    Prefixed,
    /// Le GTFS n'en décrit qu'un, que ses identifiants ne nomment pas.
    Single(&'static str),
}

impl Networks {
    /// Le réseau du GTFS, s'il n'en décrit qu'un.
    pub fn single(&self) -> Option<&'static str> {
        match self {
            Self::Prefixed => None,
            Self::Single(network) => Some(network),
        }
    }

    pub fn of<'a>(&self, id: &'a str) -> &'a str {
        match self {
            Self::Prefixed => id.split(':').next().unwrap_or(id),
            Self::Single(network) => network,
        }
    }
}

/// Ce qui suit le dernier « : » d'un identifiant : « TCAR:91 » → « 91 ».
pub fn local_id(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_network_comes_from_the_prefix_unless_there_is_only_one() {
        assert_eq!(Networks::Prefixed.of("TAE:F9"), "TAE");
        assert_eq!(Networks::Single("LIA").of("C1"), "LIA");
        assert_eq!((local_id("TCAR:91"), local_id("C1")), ("91", "C1"));
    }
}
