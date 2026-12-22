//! Boubet (Maxtrip) specifics.

use crate::sources::StopMapping;

/// Boubet lines that belong to the regular NOMAD GTFS: Boubet route id → NOMAD line number.
/// The other ones (school, urban, other departments) are not part of it.
pub const LINES: &[(&str, &str)] = &[
    // CAP ORNE 401 Putanges - Flers
    ("1854985", "401"),
    // NO_MA_D 408 Falaise-Argentan
    ("3738456", "408"),
];

/// Line by line, the stops of the regular NOMAD GTFS matching the Boubet ones, built from the stop patterns of both
/// GTFS (2026-10-12).
///
/// Boubet stops missing from this table are ignored: new ones have to be added by hand.
pub const STOP_MAPPING: StopMapping = &[
    (
        "401",
        &[
            // PUTANGES - MAIRIE PLACE → PUTANGES-LE-LAC - Mairie (Avenue du 18 juin)
            ("1854964", &["FR:61339:ZE:1166324:ATOUMOD040"]),
            // PUTANGES - COLLEGE → PUTANGES-LE-LAC - College Public Gaston Lefavrais
            ("1854965", &["FR:61339:ZE:1162558:ATOUMOD040"]),
            // LES YVETEAUX - FROMENTEL SALLE DES FETES → LES YVETEAUX - Fromentel / Salle des Fetes
            ("1854966", &["FR:61512:ZE:1167050:ATOUMOD040"]),
            // BRIOUZE GARE SNCF → BRIOUZE - Gare SNCF
            ("1854967", &["FR:61063:ZE:1165098:ATOUMOD040"]),
            // DURCET - LE ROCHER RD924 → LANDIGOU - Le Rocher (RD 924)
            ("1854968", &["FR:61221:ZE:1165014:ATOUMOD040"]),
            // FLERS - ARRET URBAIN POLE FEMME ENFANT → FLERS - Pôle Femme-Enfant
            ("1854969", &["FR:61169:ZE:1164864:ATOUMOD040"]),
            // FLERS - CITE SCOLAIRE RUE DE LA GUEROUDIERE → FLERS - Cité Scolaire (rue de la Géroudiere)
            ("1854970", &["FR:61169:ZE:1163438:ATOUMOD040"]),
            // FLERS - GARE SCOLAIRE CHAMP DE FOIRE → FLERS - Gare scolaire (Champ de Foire)
            ("1854971", &["FR:61169:ZE:1163436:ATOUMOD040"]),
            // FLERS - GARE SNCF → FLERS - Gare SNCF
            ("1854972", &["FR:61169:ZE:1165554:ATOUMOD040"]),
        ],
    ),
    (
        "408",
        &[
            // FALAISE - BOULEVARD DE LA LIBÉRATION → FALAISE - Boulevard de La Libération
            ("7481265", &["FR:14258:ZE:1164028:ATOUMOD040"]),
            // FALAISE - FONTAINE COUVERTE → FALAISE - Fontaine Couverte
            ("7481277", &["FR:14258:ZE:1152104:ATOUMOD040"]),
            // FALAISE - LYCEE GUIBRAY → FALAISE - Lycée Guibray / FALAISE - Lycée Professionnel Guibray
            ("7481267", &["FR:14258:ZE:1164030:ATOUMOD040", "FR:14258:ZE:1162824:ATOUMOD040"]),
            // FALAISE - L.P GUIBRAY → FALAISE - Lycée Professionnel Guibray
            ("7481280", &["FR:14258:ZE:1162824:ATOUMOD040"]),
            // RONAI - MAIRIE ABRIBUS → RÔNAI - Mairie
            ("7481268", &["FR:61352:ZE:1166390:ATOUMOD040"]),
            // RONAI - PIERREFITTE → RÔNAI - Pierrefitte (RD 29)
            ("7481269", &["FR:61352:ZE:1166392:ATOUMOD040"]),
            // LA HOGUETTE ST CLAIR → LA HOGUETTE - Saint-clair
            ("7481278", &["FR:14332:ZE:1161342:ATOUMOD040"]),
            // OCCAGNES - BOURG ABRIBUS → OCCAGNES - Bourg (RD 958)
            ("7481270", &["FR:61314:ZE:1166242:ATOUMOD040"]),
            // OCCAGNES - CHEMIN DE LA DIME ABRIBUS → OCCAGNES - Chemin de la Dime (RD 958)
            ("7481271", &["FR:61314:ZE:1166244:ATOUMOD040"]),
            // ARGENTAN - ARRET URBAIN MUSICIENS → ARGENTAN - Musiciens (Arret urbain)
            ("7481272", &["FR:61006:ZE:1164026:ATOUMOD040"]),
            // ARGENTAN - HOPITAL RUE DE LA REPUBLIQUE → ARGENTAN - Hôpital
            ("7481279", &["FR:61006:ZE:1164914:ATOUMOD040"]),
            // ARGENTAN - GARE SNCF → ARGENTAN - Gare SNCF
            ("7481273", &["FR:61006:ZE:1165314:ATOUMOD040"]),
            // ARGENTAN - HOTEL DE VILLE PLACE MAHE → ARGENTAN - Hôtel de Ville / Place Mahé
            ("7481274", &["FR:61006:ZE:1165310:ATOUMOD040"]),
            // ARGENTAN - COLLEGE JEAN ROSTAND → ARGENTAN - College Jean Rostand
            ("7481275", &["FR:61006:ZE:1162230:ATOUMOD040"]),
            // ARGENTAN - LYCEE GABRIEL → ARGENTAN - Lycée technique Gabriel
            ("7481276", &["FR:61006:ZE:1162216:ATOUMOD040"]),
        ],
    ),
];
