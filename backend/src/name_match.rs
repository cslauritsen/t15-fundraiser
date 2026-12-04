//! Local suggestions for linking annual fee scouts (names as a parent typed them) to TroopTrack
//! members. Nothing leaves the server: names are compared with Jaro-Winkler similarity
//! (`strsim`) and a built-in table of common nicknames. The treasurer accepts or rejects each
//! suggestion; nothing here creates a link.

use crate::db::{FeeForMatch, Suggestion, TtUser};
use std::collections::HashSet;
use strsim::jaro_winkler;

/// Groups of given names that refer to the same person. A name may be in several groups
/// ("alex" is short for Alexander and Alexandra). Spelling variants of the formal name share a
/// group.
const NICKNAMES: &[&[&str]] = &[
    &["robert", "rob", "robbie", "robby", "bob", "bobby", "bert"],
    &["william", "will", "willie", "willy", "bill", "billy", "liam"],
    &["james", "jim", "jimmy", "jamie"],
    &["john", "jack", "johnny", "jon"],
    &["jonathan", "jon", "jonny", "johnny"],
    &["joseph", "joe", "joey"],
    &["michael", "mike", "mikey", "mick", "mickey"],
    &["christopher", "chris", "topher", "kit"],
    &["christian", "chris"],
    &["matthew", "matt", "matty"],
    &["nicholas", "nicolas", "nick", "nicky", "nico"],
    &["anthony", "tony"],
    &["thomas", "tom", "tommy"],
    &["daniel", "dan", "danny"],
    &["david", "dave", "davey", "davy"],
    &["richard", "rick", "ricky", "rich", "richie", "dick"],
    &["edward", "ed", "eddie", "eddy", "ted", "teddy", "ned"],
    &["theodore", "theo", "ted", "teddy"],
    &["benjamin", "ben", "benny", "benji"],
    &["samuel", "sam", "sammy"],
    &["alexander", "alex", "alec", "xander", "zander", "lex", "al"],
    &["andrew", "andy", "drew"],
    &["steven", "stephen", "steve", "stevie"],
    &["charles", "charlie", "chuck", "chas", "chaz"],
    &["henry", "hank", "harry", "hal"],
    &["harrison", "harry"],
    &["jacob", "jake"],
    &["joshua", "josh"],
    &["zachary", "zachery", "zach", "zack", "zak"],
    &["timothy", "tim", "timmy"],
    &["patrick", "pat", "paddy"],
    &["peter", "pete"],
    &["gregory", "greg"],
    &["jeffrey", "geoffrey", "jeff", "geoff"],
    &["kenneth", "ken", "kenny"],
    &["ronald", "ron", "ronnie"],
    &["donald", "don", "donnie"],
    &["douglas", "doug"],
    &["gerald", "jerry", "gerry"],
    &["jeremiah", "jeremy", "jerry"],
    &["lawrence", "laurence", "larry"],
    &["leonard", "leo", "len", "lenny"],
    &["raymond", "ray"],
    &["frederick", "fred", "freddie", "freddy"],
    &["francis", "frank", "frankie"],
    &["gabriel", "gabe"],
    &["nathaniel", "nathan", "nate", "nat"],
    &["isaac", "ike"],
    &["maximilian", "maxwell", "max"],
    &["elijah", "eli"],
    &["elliot", "elliott", "eli"],
    &["ezekiel", "zeke"],
    &["cameron", "cam"],
    &["dominic", "dominick", "dom"],
    &["vincent", "vince", "vinny"],
    &["sebastian", "seb", "bash"],
    &["tobias", "toby"],
    &["oliver", "ollie"],
    &["abraham", "abe"],
    &["jackson", "jack"],
    &["mitchell", "mitch"],
    &["russell", "russ"],
    &["calvin", "cal"],
    &["caleb", "cal"],
    &["augustus", "august", "augie", "gus"],
    &["elizabeth", "liz", "lizzie", "lizzy", "beth", "betsy", "betty", "eliza", "liza", "libby", "ellie"],
    &["katherine", "catherine", "kathryn", "kate", "katie", "katy", "kat", "kathy", "cathy", "kitty"],
    &["margaret", "maggie", "meg", "peggy", "greta", "margie"],
    &["jennifer", "jen", "jenny"],
    &["jessica", "jess", "jessie"],
    &["rebecca", "becca", "becky"],
    &["abigail", "abby", "abbie", "gail"],
    &["victoria", "vicky", "vickie", "tori"],
    &["alexandra", "alex", "lexi", "alexa", "sasha", "sandra"],
    &["samantha", "sam", "sammie"],
    &["christina", "christine", "chris", "tina", "chrissy"],
    &["emily", "em", "emmy"],
    &["madeline", "madeleine", "madison", "maddie", "maddy"],
    &["olivia", "liv", "livvy"],
    &["isabella", "isabel", "isabelle", "izzy", "bella", "isa"],
    &["gabriella", "gabrielle", "gabby", "ella"],
    &["natalie", "nat"],
    &["eleanor", "ellie", "nora", "nell"],
    &["josephine", "jo", "josie"],
    &["susan", "sue", "susie"],
    &["patricia", "pat", "patty", "trish"],
    &["penelope", "penny"],
    &["evelyn", "evie"],
    &["charlotte", "charlie", "lottie"],
];

const SUFFIXES: &[&str] = &["jr", "sr", "ii", "iii", "iv"];

/// Lowercase words of a name part, punctuation dropped and Jr./Sr./II-style suffixes removed:
/// "O'Brien-Smith Jr." -> ["obrien", "smith"].
fn words(s: &str) -> Vec<String> {
    let cleaned: String = s
        .chars()
        .filter(|c| *c != '\'' && *c != '’' && *c != '.')
        .map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { ' ' })
        .collect();
    cleaned.split_whitespace().filter(|w| !SUFFIXES.contains(w)).map(str::to_string).collect()
}

fn same_nickname_group(a: &str, b: &str) -> bool {
    NICKNAMES.iter().any(|g| g.contains(&a) && g.contains(&b))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum First {
    Same,
    Nickname,
    /// One is the start of the other ("Alex", "Alexander").
    Short,
    Typo,
    Different,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Last {
    Same,
    /// One hyphenated or two-word surname contains the other ("Garcia" in "Garcia Lopez").
    Part,
    Typo,
    Different,
}

fn compare_first(typed: &str, real: &str) -> First {
    let (t, r) = (words(typed), words(real));
    let (Some(t), Some(r)) = (t.first(), r.first()) else {
        return First::Different;
    };
    if t == r {
        First::Same
    } else if same_nickname_group(t, r) {
        First::Nickname
    } else if t.len().min(r.len()) >= 3 && (t.starts_with(r.as_str()) || r.starts_with(t.as_str())) {
        First::Short
    } else if jaro_winkler(t, r) >= 0.9 {
        First::Typo
    } else {
        First::Different
    }
}

fn compare_last(typed: &str, real: &str) -> Last {
    let (t, r) = (words(typed), words(real));
    if t.is_empty() || r.is_empty() {
        return Last::Different;
    }
    let (tj, rj) = (t.concat(), r.concat());
    if tj == rj {
        Last::Same
    } else if t.iter().all(|w| r.contains(w)) || r.iter().all(|w| t.contains(w)) {
        Last::Part
    } else if jaro_winkler(&tj, &rj) >= 0.92 {
        Last::Typo
    } else {
        Last::Different
    }
}

/// Confidence rank (3 high .. 1 low) and reason for one pair, or None if it isn't plausible.
/// `only_one_with_last` says the member is the only matchable one with that exact last name.
fn rate(fee: &FeeForMatch, m: &TtUser, only_one_with_last: bool) -> Option<(u8, String)> {
    let first = compare_first(&fee.scout_first_name, &m.first_name);
    let last = compare_last(&fee.scout_last_name, &m.last_name);
    let typed = fee.scout_first_name.trim();
    let real = m.first_name.trim();
    let first_why = match first {
        First::Same => "first name matches".to_string(),
        First::Nickname => format!("“{typed}” is a common nickname for {real}"),
        First::Short => format!("“{typed}” is a short form of {real}"),
        First::Typo => format!("first name “{typed}” looks like a typo of {real}"),
        First::Different => format!("first name differs (“{typed}”)"),
    };
    let last_why = match last {
        Last::Same => "last name matches".to_string(),
        Last::Part => format!("last name “{}” is part of {}", fee.scout_last_name.trim(), m.last_name.trim()),
        Last::Typo => format!("last name “{}” looks like a typo of {}", fee.scout_last_name.trim(), m.last_name.trim()),
        Last::Different => return None,
    };
    let rank = match (last, first) {
        (_, First::Different) if last == Last::Same && only_one_with_last => 1,
        (_, First::Different) => return None,
        (Last::Same, First::Same | First::Nickname | First::Short) => 3,
        (Last::Same, First::Typo) | (Last::Part | Last::Typo, First::Same | First::Nickname | First::Short) => 2,
        _ => 1,
    };
    let why = if first == First::Different {
        format!("only scout with the last name {}; {first_why}", m.last_name.trim())
    } else {
        format!("{first_why}; {last_why}")
    };
    Some((rank, why))
}

/// At most one suggestion per fee row: the best plausible member that isn't a pair in
/// `rejected` (annual_fee_id, tt_user_id). When the best two candidates have the same confidence
/// ("Sam" for Samuel or Samantha, "Jon" for John or Jonathan), the row is left for the treasurer
/// to link by hand.
pub fn suggest(fees: &[FeeForMatch], roster: &[TtUser], rejected: &HashSet<(i64, i64)>) -> Vec<Suggestion> {
    let last_key = |s: &str| words(s).concat();
    fees.iter()
        .filter_map(|f| {
            let same_last = roster.iter().filter(|m| last_key(&m.last_name) == last_key(&f.scout_last_name)).count();
            let mut cands: Vec<(u8, &TtUser, String)> = roster
                .iter()
                .filter(|m| !rejected.contains(&(f.annual_fee_id, m.tt_user_id)))
                .filter_map(|m| rate(f, m, same_last == 1).map(|(rank, why)| (rank, m, why)))
                .collect();
            cands.sort_by_key(|c| std::cmp::Reverse(c.0));
            let best = cands.first()?;
            if cands.get(1).is_some_and(|next| next.0 == best.0) {
                return None;
            }
            Some(Suggestion {
                annual_fee_id: f.annual_fee_id,
                tt_user_id: best.1.tt_user_id,
                confidence: ["low", "medium", "high"][usize::from(best.0) - 1].to_string(),
                reason: best.2.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MemberKind;

    fn fee(id: i64, first: &str, last: &str) -> FeeForMatch {
        FeeForMatch {
            annual_fee_id: id,
            scout_first_name: first.into(),
            scout_last_name: last.into(),
            payer_name: "Parent".into(),
            paid_at: "2026-09-01T00:00:00Z".into(),
        }
    }

    fn member(id: i64, first: &str, last: &str) -> TtUser {
        TtUser { tt_user_id: id, first_name: first.into(), last_name: last.into(), kind: MemberKind::Youth }
    }

    fn roster() -> Vec<TtUser> {
        vec![
            member(1, "Robert", "Smith"),
            member(2, "Katie", "Brown"),
            member(3, "Alexander", "Garcia-Lopez"),
            member(4, "Samuel", "Lee"),
            member(5, "Samantha", "Lee"),
            member(6, "Jonathan", "O'Brien"),
            member(7, "Mary", "Smith"),
        ]
    }

    fn one(first: &str, last: &str) -> Option<(i64, String, String)> {
        suggest(&[fee(100, first, last)], &roster(), &HashSet::new())
            .pop()
            .map(|s| (s.tt_user_id, s.confidence, s.reason))
    }

    #[test]
    fn nicknames_short_forms_and_typos() {
        let (id, conf, why) = one("Bobby", "Smith").unwrap();
        assert_eq!((id, conf.as_str()), (1, "high"));
        assert_eq!(why, "“Bobby” is a common nickname for Robert; last name matches");
        assert_eq!(one("katie", "Brwon").map(|s| (s.0, s.1)), Some((2, "medium".into())));
        assert_eq!(one("Alex", "Garcia").map(|s| (s.0, s.1)), Some((3, "medium".into())));
        assert_eq!(one("Jon", "OBrien Jr.").map(|s| (s.0, s.1)), Some((6, "high".into())));
        assert_eq!(one("Jonath", "O'Brien").map(|s| (s.0, s.1)), Some((6, "high".into())));
    }

    #[test]
    fn unrelated_or_ambiguous_names_get_nothing() {
        assert_eq!(one("Bobby", "Jones"), None);
        assert_eq!(one("Xavier", "Smith"), None); // two Smiths, neither fits
        assert_eq!(one("Sam", "Lee"), None); // Samuel or Samantha
        // The only Brown, but a different first name: a low-confidence guess.
        let (id, conf, why) = one("Kaitlyn", "Brown").unwrap();
        assert_eq!((id, conf.as_str()), (2, "low"));
        assert!(why.starts_with("only scout with the last name Brown"), "{why}");
    }

    #[test]
    fn rejected_pairs_are_skipped_for_the_next_best() {
        let rejected = HashSet::from([(100, 4)]);
        let s = suggest(&[fee(100, "Sam", "Lee")], &roster(), &rejected);
        assert_eq!(s.iter().map(|s| s.tt_user_id).collect::<Vec<_>>(), [5]);
        assert!(suggest(&[fee(100, "Bobby", "Smith")], &roster(), &HashSet::from([(100, 1)])).is_empty());
    }

    #[test]
    fn words_normalizes() {
        assert_eq!(words(" O'Brien-Smith  Jr. "), ["obrien", "smith"]);
        assert_eq!(words("José"), ["josé"]);
    }
}
