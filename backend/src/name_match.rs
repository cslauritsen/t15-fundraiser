//! Local suggestions for linking annual fee scouts (names as a parent typed them) to TroopTrack
//! members. Nothing leaves the server: names are compared with Jaro-Winkler similarity
//! (`strsim`) and a built-in table of common nicknames. The treasurer accepts or rejects each
//! suggestion; nothing here creates a link.

use crate::db::{FeeForMatch, MemberKind, QboCustomer, Suggestion, TtHousehold, TtUser};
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
        .flat_map(|c| if c.is_alphanumeric() { c.to_lowercase().collect::<Vec<_>>() } else { vec![' '] })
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

// ---------------------------------------------------------------------------------------------
// Household -> QBO customer candidates (prompts/qbo_invoice_import.prompt.md section 6).
// Pure and local: the treasurer confirms every link; this only ranks and explains.
// ---------------------------------------------------------------------------------------------

/// A household member as evidence: name, kind and TroopTrack email.
#[derive(Debug, Clone)]
pub struct EvidenceMember {
    pub first_name: String,
    pub last_name: String,
    pub kind: MemberKind,
    pub email: Option<String>,
}

/// What TroopTrack says about a household.
#[derive(Debug, Clone)]
pub struct HouseholdEvidence {
    pub household: TtHousehold,
    pub members: Vec<EvidenceMember>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Low => "low",
            Confidence::Medium => "medium",
            Confidence::High => "high",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub customer_id: i64,
    /// Verbatim.
    pub display_name: String,
    pub score: u32,
    pub confidence: Confidence,
    /// Human-readable, one per signal that fired, strongest first.
    pub reasons: Vec<String>,
}

/// Candidates below this score are not worth showing.
const MIN_SCORE: u32 = 20;

/// A display name or Full Name taken apart.
#[derive(Debug, Default, PartialEq)]
struct ParsedName {
    /// (first, last) guesses; either may be empty (`Smith (Alex)` gives ("", "Smith")).
    people: Vec<(String, String)>,
    /// First names inside parentheses.
    parens: Vec<String>,
    /// Every word outside the parentheses, normalised.
    words: Vec<String>,
}

fn is_suffix_token(t: &str) -> bool {
    SUFFIXES.contains(&t.trim_matches('.').to_lowercase().as_str())
}

/// Tokens of a segment without pure-number tokens ("Zoe Muller 2") and trailing Jr./Sr.
fn clean_tokens(seg: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = seg.iter().filter(|t| !t.chars().all(|c| c.is_ascii_digit())).map(|t| t.to_string()).collect();
    while v.len() > 1 && v.last().is_some_and(|t| is_suffix_token(t)) {
        v.pop();
    }
    v
}

/// Split on `/`, `&`, the word "and" and (when `commas`) commas: "Pat/Sam Smith" is two segments.
fn segments(s: &str, commas: bool) -> Vec<Vec<String>> {
    let spaced = s.replace(['/', '&'], " | ").replace(',', if commas { " | " } else { " " });
    let mut out: Vec<Vec<&str>> = vec![Vec::new()];
    for t in spaced.split_whitespace() {
        if t == "|" || t.eq_ignore_ascii_case("and") {
            out.push(Vec::new());
        } else {
            out.last_mut().expect("never empty").push(t);
        }
    }
    out.iter().map(|seg| clean_tokens(seg)).filter(|v| !v.is_empty()).collect()
}

/// `Pat Smith (Alex)`, `Smith, Pat`, `Pat/Sam Smith (Alex, Jo)`, `Pat & Sam Smith`, plain names,
/// trailing digits, apostrophes and non-ASCII letters.
fn parse_display_name(raw: &str) -> ParsedName {
    let mut out = ParsedName::default();
    // Parenthesised first names, then the rest.
    let mut rest = String::new();
    let mut inner = String::new();
    let mut depth = 0u32;
    for c in raw.chars() {
        match c {
            '(' => {
                depth += 1;
                inner.push_str(" | ");
            }
            ')' if depth > 0 => depth -= 1,
            _ if depth > 0 => inner.push(c),
            _ => rest.push(c),
        }
    }
    for seg in segments(&inner, true) {
        out.parens.push(seg[0].clone());
    }
    out.words = words(&rest).into_iter().filter(|w| !w.chars().all(|c| c.is_ascii_digit())).collect();

    if let Some((left, right)) = rest.split_once(',') {
        let last = clean_tokens(&left.split_whitespace().collect::<Vec<_>>()).join(" ");
        for seg in segments(right, true) {
            out.people.push((seg.join(" "), last.clone()));
        }
        if out.people.is_empty() && !last.is_empty() {
            out.people.push((String::new(), last));
        }
        return out;
    }
    let segs = segments(&rest, false);
    let Some(final_seg) = segs.last() else { return out };
    let family = if final_seg.len() >= 2 { final_seg.last().cloned().unwrap_or_default() } else { String::new() };
    for (i, seg) in segs.iter().enumerate() {
        let is_final = i + 1 == segs.len();
        out.people.push(match (seg.len(), is_final) {
            (1, true) if segs.len() == 1 => (String::new(), seg[0].clone()),
            (1, true) => (seg[0].clone(), String::new()),
            (1, false) => (seg[0].clone(), family.clone()),
            (n, _) => (seg[..n - 1].join(" "), seg[n - 1].clone()),
        });
    }
    out
}

fn email_addresses(s: &str) -> HashSet<String> {
    s.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|e| e.trim().to_lowercase())
        .filter(|e| e.contains('@'))
        .collect()
}

/// Lowercase alphanumeric tokens of an address with common suffixes and directions shortened, so
/// "123 North Main Street, Apt. 4" and "123 N Main St Apt 4" agree.
fn address_tokens(s: &str) -> Vec<String> {
    const ABBREV: &[(&str, &str)] = &[
        ("street", "st"),
        ("avenue", "ave"),
        ("road", "rd"),
        ("drive", "dr"),
        ("lane", "ln"),
        ("court", "ct"),
        ("boulevard", "blvd"),
        ("circle", "cir"),
        ("place", "pl"),
        ("terrace", "ter"),
        ("parkway", "pkwy"),
        ("highway", "hwy"),
        ("trail", "trl"),
        ("square", "sq"),
        ("apartment", "apt"),
        ("suite", "ste"),
        ("north", "n"),
        ("south", "s"),
        ("east", "e"),
        ("west", "w"),
        ("northeast", "ne"),
        ("northwest", "nw"),
        ("southeast", "se"),
        ("southwest", "sw"),
    ];
    words(s)
        .into_iter()
        .map(|w| ABBREV.iter().find(|(long, _)| *long == w).map_or(w, |(_, short)| short.to_string()))
        .collect()
}

/// True when the household's street line and ZIP both appear in the billing address. A missing
/// street or ZIP never counts.
fn same_address(h: &TtHousehold, billing: &[String]) -> bool {
    let street = address_tokens(&h.line1);
    let zip: String = h.zip_code.chars().filter(char::is_ascii_digit).take(5).collect();
    if street.is_empty() || zip.len() < 5 || billing.is_empty() {
        return false;
    }
    billing.windows(street.len()).any(|w| w == street.as_slice()) && billing.contains(&zip)
}

/// Words that say "household" rather than naming a family.
const HOUSEHOLD_FILLER: &[&str] = &["home", "family", "household", "residence", "house", "the", "and"];

struct IndexEntry {
    id: i64,
    display_name: String,
    display: ParsedName,
    full: ParsedName,
    emails: HashSet<String>,
    address: Vec<String>,
}

/// Parsed snapshot customers, built once per page and ranked against each household. Customers
/// missing from the latest snapshot are never candidates.
pub struct CustomerIndex {
    entries: Vec<IndexEntry>,
}

impl CustomerIndex {
    pub fn new(customers: &[QboCustomer]) -> Self {
        let entries = customers
            .iter()
            .filter(|c| c.missing_since.is_none())
            .map(|c| IndexEntry {
                id: c.id,
                display_name: c.display_name.clone(),
                display: parse_display_name(&c.display_name),
                full: parse_display_name(&c.full_name),
                emails: email_addresses(&c.emails),
                address: address_tokens(&c.billing_address),
            })
            .collect();
        CustomerIndex { entries }
    }

    /// The best `limit` customers for `h`, best first. Nothing below a small evidence threshold.
    pub fn rank(&self, h: &HouseholdEvidence, limit: usize) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = self.entries.iter().filter_map(|e| score_entry(h, e)).collect();
        out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.display_name.cmp(&b.display_name)));
        out.truncate(limit);
        out
    }
}

/// Convenience for one-off use and tests.
pub fn rank_candidates(h: &HouseholdEvidence, customers: &[QboCustomer], limit: usize) -> Vec<Candidate> {
    CustomerIndex::new(customers).rank(h, limit)
}

/// (points, text) for how well a parsed person matches a member, or None.
fn person_match(first: &str, last: &str, m: &EvidenceMember) -> Option<u32> {
    let pts = match (compare_first(first, &m.first_name), compare_last(last, &m.last_name)) {
        (First::Same, Last::Same) => 40,
        (First::Nickname | First::Short, Last::Same) => 32,
        (First::Same | First::Nickname | First::Short, Last::Part) => 25,
        (First::Typo, Last::Same) | (First::Same, Last::Typo) => 20,
        _ => return None,
    };
    // A scout's own name as the customer is much weaker evidence than a parent's.
    Some(if m.kind == MemberKind::Youth { pts.min(20) } else { pts })
}

fn score_entry(h: &HouseholdEvidence, e: &IndexEntry) -> Option<Candidate> {
    let mut signals: Vec<(u32, String)> = Vec::new();

    // Shared email address.
    let shared = h
        .members
        .iter()
        .filter_map(|m| m.email.as_deref())
        .flat_map(email_addresses)
        .find(|a| e.emails.contains(a));
    if let Some(addr) = shared {
        signals.push((50, format!("shares the email address {addr} with a household member")));
    }

    // A member's first and last name in the display name or Full Name; the best one counts.
    let mut best: Option<(u32, String)> = None;
    for (src, label) in [(&e.display, "customer name"), (&e.full, "Full Name")] {
        for (first, last) in &src.people {
            for m in &h.members {
                if let Some(pts) = person_match(first, last, m)
                    && best.as_ref().is_none_or(|b| pts > b.0)
                {
                    let who = if m.kind == MemberKind::Youth { "scout" } else { "adult" };
                    best = Some((pts, format!("{who} {} {} matches the {label}", m.first_name.trim(), m.last_name.trim())));
                }
            }
        }
    }
    if let Some(b) = best {
        signals.push(b);
    }

    // Household last name plus a scout's first name inside parentheses.
    let member_lasts: Vec<&str> = h.members.iter().map(|m| m.last_name.as_str()).collect();
    let last_matches = e.display.people.iter().chain(e.full.people.iter()).any(|(_, l)| {
        !l.is_empty() && member_lasts.iter().any(|ml| matches!(compare_last(l, ml), Last::Same | Last::Part))
    });
    if last_matches {
        'paren: for p in &e.display.parens {
            for m in h.members.iter().filter(|m| m.kind == MemberKind::Youth) {
                if matches!(compare_first(p, &m.first_name), First::Same | First::Nickname | First::Short) {
                    signals.push((35, format!("household last name with scout {} in parentheses", m.first_name.trim())));
                    break 'paren;
                }
            }
        }
    }

    // Same street address and ZIP.
    if same_address(&h.household, &e.address) {
        signals.push((30, "same street address and ZIP as the billing address".to_string()));
    }

    // Household name (TroopTrack's "Smith Home" matches "Smith ...").
    let hh_words: Vec<String> = words(&h.household.name).into_iter().filter(|w| !HOUSEHOLD_FILLER.contains(&w.as_str())).collect();
    if !hh_words.is_empty() && hh_words.iter().all(|w| e.display.words.contains(w)) {
        signals.push((10, format!("household name “{}” appears in the customer name", h.household.name.trim())));
    }

    let score: u32 = signals.iter().map(|s| s.0).sum();
    if score < MIN_SCORE {
        return None;
    }
    signals.sort_by_key(|s| std::cmp::Reverse(s.0));
    let confidence = match score {
        70.. => Confidence::High,
        40..=69 => Confidence::Medium,
        _ => Confidence::Low,
    };
    Some(Candidate {
        customer_id: e.id,
        display_name: e.display_name.clone(),
        score,
        confidence,
        reasons: signals.into_iter().map(|s| s.1).collect(),
    })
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
        assert_eq!(words("ÉLAN Müller"), ["élan", "müller"]);
    }

    // ---- Household -> customer ranking (invented data only) ----

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn display_name_patterns_parse() {
        let p = parse_display_name("Pat Smith (Alex)");
        assert_eq!((p.people, p.parens), (vec![pair("Pat", "Smith")], vec!["Alex".to_string()]));
        let p = parse_display_name("Smith, Pat");
        assert_eq!(p.people, [pair("Pat", "Smith")]);
        let p = parse_display_name("Pat/Sam Smith (Alex)");
        assert_eq!(p.people, [pair("Pat", "Smith"), pair("Sam", "Smith")]);
        assert_eq!(p.parens, ["Alex"]);
        let p = parse_display_name("Pat & Sam Smith (Alex, Jo)");
        assert_eq!(p.people, [pair("Pat", "Smith"), pair("Sam", "Smith")]);
        assert_eq!(p.parens, ["Alex", "Jo"]);
        let p = parse_display_name("Smith, Pat/Sam (Alex)");
        assert_eq!(p.people, [pair("Pat", "Smith"), pair("Sam", "Smith")]);
        assert_eq!(parse_display_name("Pat Smith 2").people, [pair("Pat", "Smith")]);
        assert_eq!(parse_display_name("Pat Smith Jr.").people, [pair("Pat", "Smith")]);
        assert_eq!(parse_display_name("Pat O'Neil").people, [pair("Pat", "O'Neil")]);
        assert_eq!(parse_display_name("Zoë  Müller").people, [pair("Zoë", "Müller")]);
        assert_eq!(parse_display_name("Smith (Alex)").people, [pair("", "Smith")]);
        assert_eq!(parse_display_name("").people, Vec::<(String, String)>::new());
    }

    fn cust(id: i64, name: &str, emails: &str, full: &str, addr: &str) -> QboCustomer {
        QboCustomer {
            id,
            display_name: name.into(),
            emails: emails.into(),
            full_name: full.into(),
            phone: String::new(),
            billing_address: addr.into(),
            first_seen_upload: 1,
            last_seen_upload: 1,
            missing_since: None,
        }
    }

    fn mem(first: &str, last: &str, kind: MemberKind, email: Option<&str>) -> EvidenceMember {
        EvidenceMember { first_name: first.into(), last_name: last.into(), kind, email: email.map(str::to_string) }
    }

    fn smith_household() -> HouseholdEvidence {
        HouseholdEvidence {
            household: TtHousehold {
                tt_household_id: 10,
                name: "Smith Home".into(),
                line1: "12 Oak Street".into(),
                line2: String::new(),
                city: "Anytown".into(),
                state: "OH".into(),
                zip_code: "44100".into(),
            },
            members: vec![
                mem("Patrick", "Smith", MemberKind::Adult, Some("Pat@Example.com")),
                mem("Alexander", "Smith", MemberKind::Youth, None),
            ],
        }
    }

    fn names(c: &[Candidate]) -> Vec<&str> {
        c.iter().map(|c| c.display_name.as_str()).collect()
    }

    #[test]
    fn ranks_the_real_family_first_across_name_patterns() {
        let customers = vec![
            cust(1, "Pat Smith (Alex)", "", "", ""),
            cust(2, "Smith, Pat", "", "", ""),
            cust(3, "Pat/Sam Smith (Alex)", "", "", ""),
            cust(4, "Jordan Jones (Robin)", "", "", ""),
            cust(5, "Smith Hardware", "", "", ""),
            cust(6, "Pat Smith 2", "", "", ""),
        ];
        let got = rank_candidates(&smith_household(), &customers, 5);
        // Parent plus scout in parentheses beats the parent alone; unrelated names are absent.
        assert_eq!(got[0].display_name, "Pat Smith (Alex)");
        let score_of = |n: &str| got.iter().find(|c| c.display_name == n).unwrap().score;
        assert!(score_of("Pat Smith (Alex)") > score_of("Pat Smith 2"));
        for n in ["Smith, Pat", "Pat/Sam Smith (Alex)", "Pat Smith 2"] {
            assert!(names(&got).contains(&n), "{n} in {:?}", names(&got));
        }
        assert!(!names(&got).contains(&"Jordan Jones (Robin)"));
        assert!(!names(&got).contains(&"Smith Hardware"), "surname alone is not evidence");
        assert!(got[0].reasons.iter().any(|r| r.contains("adult Patrick Smith")), "{:?}", got[0].reasons);
        assert!(got[0].reasons.iter().any(|r| r.contains("scout Alexander in parentheses")), "{:?}", got[0].reasons);
    }

    #[test]
    fn shared_email_is_case_insensitive_and_handles_several_addresses() {
        let customers = vec![cust(1, "Totally Different", "x@example.org, PAT@example.COM", "", ""), cust(2, "Other", "x@example.org", "", "")];
        let got = rank_candidates(&smith_household(), &customers, 5);
        assert_eq!(names(&got), ["Totally Different"]);
        assert_eq!(got[0].confidence, Confidence::Medium);
        assert!(got[0].reasons[0].contains("pat@example.com"), "{:?}", got[0].reasons);
    }

    #[test]
    fn address_needs_street_and_zip_and_normalises_suffixes() {
        let h = smith_household();
        let same = cust(1, "Unrelated Name", "", "", "12 Oak St\nAnytown, OH 44100");
        assert_eq!(names(&rank_candidates(&h, std::slice::from_ref(&same), 5)), ["Unrelated Name"]);
        let upper = cust(1, "Unrelated Name", "", "", "12 OAK STREET., Anytown OH 44100-1234");
        assert_eq!(rank_candidates(&h, &[upper], 5).len(), 1);
        let other_zip = cust(2, "Unrelated Name", "", "", "12 Oak St, Anytown OH 55555");
        assert!(rank_candidates(&h, &[other_zip], 5).is_empty());
        let other_street = cust(3, "Unrelated Name", "", "", "120 Oak St, Anytown OH 44100");
        assert!(rank_candidates(&h, &[other_street], 5).is_empty());
        // Missing addresses never count, on either side.
        let mut bare = smith_household();
        bare.household.line1.clear();
        assert!(rank_candidates(&bare, std::slice::from_ref(&same), 5).is_empty());
        let mut no_zip = smith_household();
        no_zip.household.zip_code.clear();
        assert!(rank_candidates(&no_zip, &[same], 5).is_empty());
        assert!(rank_candidates(&h, &[cust(4, "Unrelated Name", "", "", "")], 5).is_empty());
    }

    #[test]
    fn nicknames_full_name_and_typos_count() {
        let h = smith_household();
        // "Pat" is a nickname for Patrick; the match can come from Full Name instead.
        let by_full = cust(1, "Smith Family Trust", "", "Pat Smith", "");
        let got = rank_candidates(&h, &[by_full], 5);
        assert_eq!(got.len(), 1);
        assert!(got[0].reasons.iter().any(|r| r.contains("Full Name")), "{:?}", got[0].reasons);
        // A typo in the first name is still found, lower than the exact spelling.
        let typo = cust(2, "Patric Smith", "", "", "");
        let exact = cust(3, "Patrick Smith", "", "", "");
        let got = rank_candidates(&h, &[typo, exact], 5);
        assert_eq!(names(&got), ["Patrick Smith", "Patric Smith"]);
        // A scout's own name as the customer is weak evidence.
        let scout = cust(4, "Alex Smith", "", "", "");
        let got = rank_candidates(&h, &[scout], 5);
        assert_eq!(got[0].confidence, Confidence::Low);
    }

    #[test]
    fn apostrophes_digits_and_non_ascii_names_match() {
        let h = HouseholdEvidence {
            household: TtHousehold {
                tt_household_id: 1,
                name: "O'Neil Home".into(),
                line1: String::new(),
                line2: String::new(),
                city: String::new(),
                state: String::new(),
                zip_code: String::new(),
            },
            members: vec![mem("Zoë", "Müller-O'Neil", MemberKind::Adult, None), mem("Jo", "O'Neil", MemberKind::Youth, None)],
        };
        let customers = vec![cust(1, "Zoë  Müller-O'Neil 2", "", "", ""), cust(2, "ZOË MÜLLER", "", "", "")];
        let got = rank_candidates(&h, &customers, 5);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].display_name, "Zoë  Müller-O'Neil 2");
    }

    #[test]
    fn missing_customers_are_never_candidates_and_limit_applies() {
        let mut gone = cust(1, "Pat Smith (Alex)", "", "", "");
        gone.missing_since = Some(2);
        let customers = vec![gone, cust(2, "Pat Smith", "", "", ""), cust(3, "Patrick Smith", "", "", ""), cust(4, "Pat Smith 3", "", "", "")];
        let got = rank_candidates(&smith_household(), &customers, 2);
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|c| c.customer_id != 1));
    }
}
