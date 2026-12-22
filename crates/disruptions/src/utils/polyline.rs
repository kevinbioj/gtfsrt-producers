use super::geometry::Coordinates;

/// Facteur d'échelle de l'encodage : cinq décimales, soit environ un mètre. C'est la précision que
/// l'algorithme de Google retient par défaut, et celle qu'attendent les consommateurs de
/// `Shape.encoded_polyline` — le GTFS-RT ne prévoit pas d'en déclarer une autre.
const SCALE: f64 = 1e5;

/// Encode une polyligne au format « encoded polyline » de Google, seul format que le GTFS-RT accepte
/// pour une entité `shape`.
///
/// Le principe tient en trois gestes : chaque coordonnée est arrondie au cent-millième puis écrite en
/// ÉCART au point précédent — une shape urbaine avance de quelques dizaines de mètres à la fois, et
/// l'écart tient sur bien moins de chiffres que la coordonnée ; l'écart, signé, est replié en entier
/// positif par un décalage à gauche que la valeur négative fait suivre d'une inversion binaire
/// (« zigzag ») ; l'entier est enfin découpé en tranches de cinq bits, chacune portée à `0x20` tant
/// qu'une autre la suit, puis décalée de 63 pour tomber dans les caractères imprimables.
///
/// L'arrondi se fait sur la coordonnée et non sur l'écart : arrondir les écarts ferait dériver le
/// tracé, chaque erreur s'ajoutant à la précédente tout au long de la polyligne.
pub fn encode_polyline(points: impl IntoIterator<Item = Coordinates>) -> String {
    let mut encoded = String::new();
    let mut previous = (0, 0);

    for Coordinates { latitude, longitude } in points {
        let scaled = (round(latitude * SCALE), round(longitude * SCALE));
        encode_value(&mut encoded, scaled.0 - previous.0);
        encode_value(&mut encoded, scaled.1 - previous.1);
        previous = scaled;
    }

    encoded
}

/// L'entier le plus proche, une moitié s'arrondissant vers le haut, fût-elle négative.
pub fn round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

/// Un écart signé, tel qu'il s'écrit : zigzag, tranches de cinq bits, décalage de 63.
fn encode_value(out: &mut String, value: i64) {
    let mut remaining = if value < 0 { !(value << 1) } else { value << 1 };
    while remaining >= 0x20 {
        out.push(char::from((0x20 | (remaining & 0x1f)) as u8 + 63));
        remaining >>= 5;
    }
    out.push(char::from(remaining as u8 + 63));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_the_reference_example() {
        let points = [(38.5, -120.2), (40.7, -120.95), (43.252, -126.453)];
        let points = points.map(|(latitude, longitude)| Coordinates { latitude, longitude });
        assert_eq!(encode_polyline(points), "_p~iF~ps|U_ulLnnqC_mqNvxq`@");
    }
}
