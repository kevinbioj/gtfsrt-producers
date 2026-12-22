use std::sync::Arc;

use super::model::DetourTerminus;
use crate::config::DETOUR_REJOIN_OFFSET;
use crate::utils::geometry::{Coordinates, Polyline, project_on_shape};

/// Un tracé à coudre, et le bout de la course qu'il remplace s'il en déclare un.
#[derive(Clone, Copy, Debug)]
pub struct DrawnPath<'a> {
    pub points: &'a [Coordinates],
    pub terminus: Option<DetourTerminus>,
}

/// Ce que donne une recouture : le trajet complet, et de quoi juger les raccords.
#[derive(Debug)]
pub struct SplicedShape {
    pub shape: Arc<Polyline>,
    /// Pour chaque point du trajet, son rang dans l'itinéraire d'origine s'il en vient, `None` s'il
    /// vient d'un tracé dessiné. C'est ce qui reporte une abscisse de l'itinéraire sur le trajet
    /// recousu (cf. `build_itinerary`).
    pub origins: Vec<Option<usize>>,
    /// Écart à l'itinéraire du premier point de chaque tracé cousu, en kilomètres, dans l'ordre —
    /// sauf celui qui ouvre la course, qui n'en diverge pas.
    pub start_offsets: Vec<f64>,
    /// Vrai si le trajet revient sur l'itinéraire après le dernier tracé cousu.
    pub rejoined: bool,
    /// Les tracés laissés de côté : ceux qui venaient après un détour sans retour — la course
    /// s'arrête au terminus provisoire et ne les atteint jamais —, qui remontaient l'itinéraire, ou
    /// qui ouvraient la course après un autre.
    pub unreachable: usize,
}

/// Recoud les tracés dessinés dans la shape de la course : ce qui précède le premier point de
/// divergence, puis le dessin, puis l'itinéraire jusqu'à la divergence suivante, et ainsi de suite.
///
/// C'est le trajet COMPLET qu'il faut publier, terminus à terminus, et non les seuls tronçons déviés :
/// `SelectedTrips.shape_id` désigne le chemin que suit le véhicule sur toute la course, et un
/// consommateur qui n'y trouverait que les détours perdrait le tracé de tout le reste. Le découpage ne
/// coûte rien — [`Polyline::distances`] porte déjà l'abscisse curviligne de chaque point.
///
/// Plusieurs tracés parce qu'une course peut être déviée en plusieurs endroits disjoints : deux
/// chantiers sur le même axe. Ils sont cousus dans l'ordre où la course les rencontre — celui de leur
/// point de divergence sur l'itinéraire —, et non dans celui où ils ont été déclarés : rien ne dit que
/// deux infos trafic se succèdent dans le sens de la marche.
///
/// Le point de divergence d'un tracé est le projeté de son PREMIER point, et lui seul commande la
/// coupe.
///
/// La course ne reprend son itinéraire que si le tracé l'a RAMENÉE dessus : son dernier point doit
/// tomber sur la ligne — à moins de [`DETOUR_REJOIN_OFFSET`] — et en aval du point de divergence,
/// faute de quoi la course remonterait. Un tracé qui s'arrête à l'écart de l'itinéraire s'y arrête
/// pour de bon, et le trajet publié s'achève là.
///
/// Un tracé peut aussi DÉCLARER qu'il remplace un bout de la course, et plus rien ne se devine de sa
/// géométrie à ce bout-là :
///
///  - « start » : la course commence à son premier point. Rien de l'itinéraire ne le précède, où qu'il
///    tombe — c'est un terminus provisoire en amont, ou la ligne prise en cours de route. Il passe
///    avant tous les autres tracés ; son autre bout rejoint l'itinéraire selon la règle commune ;
///  - « end » : la course s'achève à son dernier point, même posé sur la ligne — un demi-tour à un
///    arrêt de l'itinéraire, un terminus provisoire en bord de ligne.
///
/// Les tracés qui suivaient un tracé sans retour, ou qui en ouvrent un second, sont hors d'atteinte,
/// et [`SplicedShape::unreachable`] les compte.
///
/// Rien n'est refusé pour cause de raccord douteux. Les écarts aux points de divergence sont rapportés
/// ([`SplicedShape::start_offsets`]) pour que l'appelant les signale, pas pour qu'il renonce. Le seul
/// échec possible — `None` — est la dégénérescence : aucun tracé exploitable, ou un itinéraire de moins
/// de deux points. Il n'y a alors littéralement rien à coudre. Tout le reste est publié : un tracé
/// imparfait vaut mieux qu'une déviation sans tracé, et c'est à l'éditeur, qui montre le résultat, de
/// dire qu'il est imparfait.
pub fn splice_shape(original: &Polyline, drawn: &[DrawnPath]) -> Option<SplicedShape> {
    if original.len() < 2 {
        return None;
    }

    /// Chaque tracé rapporté à l'itinéraire : où il le quitte, où il le rejoint.
    struct Projected<'a> {
        points: &'a [Coordinates],
        from: f64,
        to: f64,
        /// `None` pour un tracé qui ouvre la course : il n'a pas de point de divergence.
        offset: Option<f64>,
        /// Le tracé ramène-t-il la course sur l'itinéraire ?
        rejoins: bool,
    }
    let mut projected: Vec<Projected> = Vec::new();
    let mut degenerate = 0;

    for DrawnPath { points, terminus } in drawn {
        let ends = match points {
            [first, .., last] => project_on_shape(original, *first, None).zip(project_on_shape(original, *last, None)),
            _ => None,
        };
        let Some((from, to)) = ends else {
            degenerate += 1;
            continue;
        };

        // Un tracé qui ouvre la course diverge « avant le début » : il passe devant tous les autres, et
        // rien de l'itinéraire ne vient avant lui.
        let opens = *terminus == Some(DetourTerminus::Start);
        projected.push(Projected {
            points,
            from: if opens { f64::NEG_INFINITY } else { from.distance },
            to: to.distance,
            offset: (!opens).then_some(from.offset),
            rejoins: *terminus != Some(DetourTerminus::End)
                && to.offset <= DETOUR_REJOIN_OFFSET
                && (opens || to.distance > from.distance),
        });
    }

    if projected.is_empty() {
        return None;
    }
    projected.sort_by(|a, b| a.from.total_cmp(&b.from));

    let mut points: Vec<Coordinates> = Vec::new();
    let mut origins: Vec<Option<usize>> = Vec::new();
    // Reprend de l'itinéraire les points dont l'abscisse convient.
    let keep = |points: &mut Vec<Coordinates>, origins: &mut Vec<Option<usize>>, accepts: &dyn Fn(f64) -> bool| {
        for (index, distance) in original.distances.iter().enumerate() {
            if accepts(*distance) {
                points.push(original.points[index]);
                origins.push(Some(index));
            }
        }
    };
    let mut start_offsets = Vec::new();
    let mut cursor = f64::NEG_INFINITY;
    // Faux dès qu'un tracé s'achève sans retour : tout ce qui suit est hors d'atteinte.
    let mut open = true;
    let mut unreachable = degenerate;

    for path in projected {
        // Un tracé qui diverge avant le point où le précédent a rejoint l'itinéraire empiéterait sur lui :
        // la course ne peut pas remonter. On le laisse de côté plutôt que d'écrire un trajet qui revient
        // sur ses pas — le journal le dit, et l'exploitant fusionne ses segments.
        if !open || path.from < cursor {
            unreachable += 1;
            continue;
        }

        keep(&mut points, &mut origins, &|distance| distance >= cursor && distance < path.from);
        points.extend_from_slice(path.points);
        origins.resize(points.len(), None);
        start_offsets.extend(path.offset);

        if path.rejoins {
            cursor = path.to;
        } else {
            open = false;
        }
    }

    if open {
        keep(&mut points, &mut origins, &|distance| distance > cursor);
    }

    Some(SplicedShape { shape: Arc::new(Polyline::new(points)), origins, start_offsets, rejoined: open, unreachable })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(latitude: f64, longitude: f64) -> Coordinates {
        Coordinates { latitude, longitude }
    }

    #[test]
    fn a_detour_is_sewn_between_its_two_ends() {
        let line = Polyline::new((0..=10).map(|step| at(49.0, 1.0 + f64::from(step) * 0.01)).collect());
        let detour = [at(49.0, 1.025), at(49.01, 1.04), at(49.0, 1.055)];

        let spliced = splice_shape(&line, &[DrawnPath { points: &detour, terminus: None }]).unwrap();
        assert!(spliced.rejoined);
        assert_eq!(spliced.origins[..3], [Some(0), Some(1), Some(2)]);
        assert_eq!(spliced.origins[3..6], [None, None, None]);
        assert_eq!(spliced.origins[6..], [Some(6), Some(7), Some(8), Some(9), Some(10)]);

        let ends = [DrawnPath { points: &detour, terminus: Some(DetourTerminus::End) }];
        assert_eq!(splice_shape(&line, &ends).unwrap().origins.len(), 6);
        assert!(splice_shape(&line, &[]).is_none());
    }
}
