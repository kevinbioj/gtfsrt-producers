//! L'ordre alphabétique français, accents compris — celui de l'interface.
use std::cmp::Ordering;
use std::sync::LazyLock;

use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;

fn collator(numeric: bool, strength: Strength) -> CollatorBorrowed<'static> {
    let mut preferences = CollatorPreferences::from(&locale!("fr"));
    preferences.numeric_ordering = numeric.then_some(CollationNumericOrdering::True);
    let mut options = CollatorOptions::default();
    options.strength = Some(strength);
    Collator::try_new(preferences, options).expect("French is built in")
}

/// L'ordre des noms : casse et accents ne départagent que des noms par ailleurs égaux.
pub fn by_name(a: &str, b: &str) -> Ordering {
    static NAMES: LazyLock<CollatorBorrowed> = LazyLock::new(|| collator(false, Strength::Tertiary));
    NAMES.compare(a, b)
}

/// L'ordre des numéros : « F2 » avant « F10 ».
pub fn by_number(a: &str, b: &str) -> Ordering {
    static NUMBERS: LazyLock<CollatorBorrowed> = LazyLock::new(|| collator(true, Strength::Tertiary));
    NUMBERS.compare(a, b)
}

/// [`by_name`], casse et accents ignorés : « été » et « Ete » s'y valent.
pub fn by_letters(a: &str, b: &str) -> Ordering {
    static LETTERS: LazyLock<CollatorBorrowed> = LazyLock::new(|| collator(false, Strength::Primary));
    LETTERS.compare(a, b)
}

/// [`by_number`], casse et accents ignorés.
pub fn by_letters_and_number(a: &str, b: &str) -> Ordering {
    static LETTERS: LazyLock<CollatorBorrowed> = LazyLock::new(|| collator(true, Strength::Primary));
    LETTERS.compare(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_as_in_french() {
        let mut names = ["Zola", "F10", "Église", "Eglise", "F2", "École"];
        names.sort_by(|a, b| by_number(a, b));
        assert_eq!(names, ["École", "Eglise", "Église", "F2", "F10", "Zola"]);
        assert_eq!(by_letters("été", "ETE"), Ordering::Equal);
    }
}
