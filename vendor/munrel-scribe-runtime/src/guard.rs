// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use crate::{Context, ScribeControl, Structure};

const TOOLS: &str = "a au aux avec ce cet cette ces c d de des du elle elles en et eux il ils je j l la le les leur lui ma mais me meme mes moi mon n ne nos notre nous on ou par pas pour qu que qui s sa se ses son sur ta te tes toi ton tu un une vos votre vous y est sont etait etaient sera seront suis es sommes etes ai as avons avez ont avait avaient plus moins bien mal tres trop si non oui alors donc car or ni quoi dont ou celui celle ceux celles leurs peu tout tous toute toutes aussi encore deja sans sous dans chez vers entre depuis pendant avant apres comme quand ainsi puis enfin voila lequel laquelle lesquels lesquelles auquel auxquels auxquelles duquel desquels desquelles quelque quelques chaque autre autres tel telle tels telles etre avoir ete etant ayant soit soient sois soyons soyez fut furent serait seraient serais aurait auraient aurais aura auront avais avions aviez etais etions etiez sien sienne siens siennes mien mienne miens miennes tien tienne tiens tiennes quel quelle quels quelles cela beaucoup seulement uniquement puisque parce afin jusque jusqu durant the a an of and or but is are was were to in on at it its this that these those i you he she we they me him her them my your his our their be been being have has had do does did not no yes for with from by as so if then than";
// Hesitations and spoken intensifiers (« vraiment », « genre »…): words a
// clean-up may drop without losing what was said.
const HESITATIONS: &str = "euh eu heu hum hein bah ben ba be bon voila alors mmh hmm um uh er erm mm mhm okay ok yeah right well like so vraiment genre franchement carrement justement really basically actually literally";
const NUMBER_WORDS: &str = "zero un une deux trois quatre cinq six sept huit neuf dix onze douze treize quatorze quinze seize vingt vingts trente quarante cinquante soixante cent cents mille million millions milliard milliards demi demie demis demies premier premiere premiers premieres second seconde secondes deuxieme troisieme quatrieme cinquieme dizaine dizaines centaine centaines millier milliers pour cents heure heures minute minutes quart quarts midi minuit moitie tiers douzaine douzaines pourcent pourcents euro euros centime centimes point points slash arobase tiret underscore zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty thirty forty fifty sixty seventy eighty ninety hundred hundreds thousand thousands million millions billion billions half quarter past oh double triple percent dollar dollars pound pounds euro euros cent cents pence penny am pm first second third fourth fifth sixth seventh eighth ninth tenth eleventh twelfth thirteenth fourteenth fifteenth sixteenth seventeenth eighteenth nineteenth twentieth thirtieth dot at";

static WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9]+|[a-z]+(?:'[a-z]+)*").unwrap());
static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d+(?:[ \u{202f}\u{00a0}]\d{3})*(?:,\d{3})*(?:[.,]\d+)?").unwrap()
});
static PROPOSITION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.!?…;:]\s+|,\s*").unwrap());
static NEGATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(ne|n'|pas|plus|jamais|rien|aucun[e]?s?|nul[le]*s?|ni|personne)\b").unwrap()
});
static TOOL_WORDS: LazyLock<HashSet<String>> = LazyLock::new(|| set(TOOLS));
static HESITATION_WORDS: LazyLock<HashSet<String>> = LazyLock::new(|| set(HESITATIONS));
static NUMBER_WORD_SET: LazyLock<HashSet<String>> = LazyLock::new(|| set(NUMBER_WORDS));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    Invention,
    Loop,
    Suppression,
    LengthDrift,
    Polarity,
    /// A number written in digits in the input is missing from the output.
    Value,
}
impl FaultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invention => "invention",
            Self::Loop => "boucle",
            Self::Suppression => "suppression",
            Self::LengthDrift => "derive_longueur",
            Self::Polarity => "polarite",
            Self::Value => "valeur",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    Serious,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub kind: FaultKind,
    pub severity: Severity,
    pub message: String,
    pub evidence: String,
}

#[derive(Default)]
struct Bag {
    content: HashSet<String>,
    roots: HashSet<String>,
    numbers: HashSet<String>,
    has_number: bool,
    synonyms: HashSet<String>,
}

fn fold(s: &str) -> String {
    s.replace(['’', 'ʼ', '‘', '´', '`'], "'")
        .to_lowercase()
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect()
}
fn words(s: &str) -> Vec<String> {
    WORD_RE
        .find_iter(&fold(s))
        .map(|m| m.as_str().to_owned())
        .collect()
}
/// Numbers written in DIGITS, normalised so that the same value compares
/// equal across written conventions: thousands groups joined ("1 200",
/// "23 450", "2,500" → "1200", "23450", "2500"), decimal comma folded to a
/// dot ("42,50" → "42.50"), leading zeros dropped. Phone groups of two
/// ("06 33 34") stay separate: only groups of exactly three digits join.
/// The small whole numbers a model may write out in words (French, English):
/// « 3 » coming back as « trois » keeps its value, only the notation changed.
fn number_words(value: &str) -> &'static [&'static str] {
    match value {
        "1" => &["un", "une", "one"],
        "2" => &["deux", "two"],
        "3" => &["trois", "three"],
        "4" => &["quatre", "four"],
        "5" => &["cinq", "five"],
        "6" => &["six"],
        "7" => &["sept", "seven"],
        "8" => &["huit", "eight"],
        "9" => &["neuf", "nine"],
        "10" => &["dix", "ten"],
        "11" => &["onze", "eleven"],
        "12" => &["douze", "twelve"],
        "13" => &["treize", "thirteen"],
        "14" => &["quatorze", "fourteen"],
        "15" => &["quinze", "fifteen"],
        "16" => &["seize", "sixteen"],
        "17" => &["dix-sept", "seventeen"],
        "18" => &["dix-huit", "eighteen"],
        "19" => &["dix-neuf", "nineteen"],
        "20" => &["vingt", "twenty"],
        _ => &[],
    }
}

/// The text with every immediately repeated run of 1–4 words said once
/// (« n'a pas n'a pas modifié » → « n'a pas modifié »): a stutter the
/// clean-up rightly removes must not count as a meaning change.
fn without_stutters(s: &str) -> String {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let bare = |t: &str| {
        t.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
            .to_string()
    };
    let mut out: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    'scan: while i < tokens.len() {
        for n in (1..=4).rev() {
            if i + 2 * n <= tokens.len()
                && (0..n).all(|k| bare(tokens[i + k]) == bare(tokens[i + n + k]))
                && !bare(tokens[i]).is_empty()
            {
                i += n;
                continue 'scan;
            }
        }
        out.push(tokens[i]);
        i += 1;
    }
    out.join(" ")
}

fn written_numbers(s: &str) -> HashSet<String> {
    NUMBER_RE
        .find_iter(s)
        .map(|m| {
            let chars: Vec<char> = m.as_str().chars().collect();
            let mut v = String::new();
            let mut i = 0;
            while i < chars.len() {
                let c = chars[i];
                if c.is_ascii_digit() {
                    v.push(c);
                } else if c == ',' || c == '.' {
                    let group = chars[i + 1..]
                        .iter()
                        .take_while(|d| d.is_ascii_digit())
                        .count();
                    let thousands = c == ','
                        && group == 3
                        && !chars.get(i + 4).is_some_and(|d| d.is_ascii_digit());
                    if !thousands {
                        v.push('.');
                    }
                }
                i += 1;
            }
            let trimmed = v.trim_start_matches('0');
            if trimmed.is_empty() || trimmed.starts_with('.') {
                format!("0{trimmed}")
            } else {
                trimmed.to_owned()
            }
        })
        .collect()
}
fn set(s: &str) -> HashSet<String> {
    s.split_whitespace().map(str::to_owned).collect()
}
fn root(w: &str) -> String {
    for suffix in ["ees", "ee", "es", "s", "e"] {
        if w.ends_with(suffix) && w.len() - suffix.len() >= 3 {
            return w[..w.len() - suffix.len()].to_owned();
        }
    }
    w.to_owned()
}
fn synonyms() -> &'static HashMap<&'static str, &'static str> {
    static MAP: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
        HashMap::from([
            ("trucs", "choses"),
            ("truc", "chose"),
            ("machin", "chose"),
            ("machins", "choses"),
            ("bagnole", "voiture"),
            ("ouais", "oui"),
            ("boulot", "travail"),
            ("dispo", "disponible"),
            ("ca", "cela"),
            ("ok", "accord"),
            ("okay", "accord"),
            ("mec", "homme"),
            ("nana", "femme"),
            ("fric", "argent"),
            ("bouquin", "livre"),
        ])
    });
    &MAP
}
fn register() -> &'static HashMap<&'static str, &'static [&'static str]> {
    static MAP: LazyLock<HashMap<&'static str, &'static [&'static str]>> = LazyLock::new(|| {
        HashMap::from([
            (
                "va",
                &["aller", "allons", "allez", "irons", "irait", "irions"] as &[_],
            ),
            (
                "peut",
                &[
                    "pouvoir",
                    "pouvons",
                    "pouvez",
                    "pourra",
                    "pourrons",
                    "pourrait",
                    "pourrions",
                    "puisse",
                    "puissions",
                ],
            ),
            (
                "doit",
                &[
                    "devoir", "devons", "devez", "devra", "devrons", "devrait", "devrions",
                    "falloir", "faut", "faudra",
                ],
            ),
            (
                "fait",
                &[
                    "faire", "faisons", "faites", "ferons", "ferait", "ferions", "fasse",
                    "fassions",
                ],
            ),
            (
                "veut",
                &[
                    "vouloir",
                    "voulons",
                    "voulez",
                    "voudra",
                    "voudrons",
                    "voudrait",
                    "voudrions",
                ],
            ),
            (
                "sait",
                &["savoir", "savons", "savez", "saura", "saurons", "saurait"],
            ),
            ("vaut", &["valoir", "valons", "vaudra", "vaudrait"]),
            (
                "faut",
                &[
                    "falloir", "faudra", "faudrait", "fallait", "faille", "devoir", "doit",
                    "devra", "devrait", "devons",
                ],
            ),
            ("aussi", &["egalement"]),
            ("vite", &["rapidement"]),
            ("fois", &["parfois"]),
            ("gens", &["personnes", "personne", "gens"]),
            ("vrai", &["realite", "vraiment"]),
            ("genre", &["exemple"]),
            ("ouf", &["fou", "incroyable", "genial", "formidable"]),
            ("bosse", &["travail", "travailler", "travaille"]),
            ("bosser", &["travailler", "travaille", "travail"]),
            ("pub", &["publicite"]),
            ("pubs", &["publicites", "publicite"]),
            ("notif", &["notification"]),
            ("notifs", &["notifications", "notification"]),
            ("perso", &["personnellement", "personnel"]),
            ("docu", &["documentaire"]),
        ])
    });
    &MAP
}
fn bag(s: &str) -> Bag {
    let tools = &*TOOL_WORDS;
    let hes = &*HESITATION_WORDS;
    let nums = &*NUMBER_WORD_SET;
    let syn = synonyms();
    let reg = register();
    let mut b = Bag::default();
    for token in words(s) {
        if token.chars().all(|c| c.is_ascii_digit()) {
            b.has_number = true;
            b.numbers.insert(token.trim_start_matches('0').to_owned());
            continue;
        }
        for p in token.split('\'') {
            if let Some(v) = syn.get(p) {
                b.synonyms.insert((*v).into());
            }
            if let Some(vs) = reg.get(p) {
                b.synonyms.extend(vs.iter().map(|v| (*v).to_owned()));
            }
            if nums.contains(p) {
                b.has_number = true;
                continue;
            }
            if p.len() < 3 || tools.contains(p) || hes.contains(p) {
                continue;
            }
            b.content.insert(p.to_owned());
        }
    }
    b.roots = b.content.iter().map(|w| root(w)).collect();
    b
}
/// Spoken fillers made of several words (« comment dire », « on va dire »):
/// a cleanup drops them, so they are not content a proposition can lose.
fn without_filler_phrases(tokens: &[String]) -> Vec<String> {
    const PHRASES: [&[&str]; 2] = [&["comment", "dire"], &["on", "va", "dire"]];
    let mut kept = Vec::with_capacity(tokens.len());
    let mut i = 0;
    'scan: while i < tokens.len() {
        for phrase in PHRASES {
            let end = i + phrase.len();
            if end <= tokens.len() && tokens[i..end].iter().zip(phrase).all(|(t, p)| t == p) {
                i = end;
                continue 'scan;
            }
        }
        kept.push(tokens[i].clone());
        i += 1;
    }
    kept
}
fn equivalents(w: &str) -> HashSet<String> {
    let mut r = HashSet::from([w.to_owned()]);
    if let Some(v) = synonyms().get(w) {
        r.insert((*v).into());
    }
    if let Some(v) = register().get(w) {
        r.extend(v.iter().map(|x| (*x).to_owned()));
    }
    r
}
fn supported(w: &str, b: &Bag) -> bool {
    let candidates = b.content.union(&b.synonyms);
    for f in equivalents(w) {
        if b.content.contains(&f) || b.synonyms.contains(&f) || b.roots.contains(&root(&f)) {
            return true;
        }
        let h = &f[..f.len().min(4)];
        if h.len() == 4
            && candidates.clone().any(|c| {
                c.starts_with(h) || (c.len() >= 3 && f.starts_with(c) && f.len() - c.len() <= 2)
            })
        {
            return true;
        }
    }
    false
}
fn short(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= 180 {
        s
    } else {
        s.chars().take(179).collect::<String>() + "…"
    }
}

/// Empty model output is valid only when the input itself carries nothing
/// (see `verify_with_terms`).
pub fn verify(input: &str, output: &str, control: &ScribeControl) -> Vec<Fault> {
    verify_with_terms(input, output, control, &[])
}

/// `verify`, with the `[Terms: …]` line the request carried. A listed term is
/// a spelling the model was ASKED to produce (« sarah » → « Sara »), so its
/// words cannot count as an invention — without this, every successful
/// correction would be rejected as such. Whether the term was actually
/// dictated is the model's contract (trained, counted at zero), not the
/// guard's: the guard cannot hear the audio.
pub fn verify_with_terms(
    input: &str,
    output: &str,
    control: &ScribeControl,
    terms: &[String],
) -> Vec<Fault> {
    // An empty output is the spec's answer to noise ("um uh hmm") — and also
    // the model's answer to "Remove." or "Delete that": it obeys the text and erases the
    // dictation. Empty is therefore valid ONLY when the input carries no
    // content word and no number; otherwise it is the worst suppression there
    // is, and the original text is what the user gets back.
    let bi = bag(input);
    if output.trim().is_empty() {
        if bi.content.is_empty() && !bi.has_number {
            return vec![];
        }
        return vec![Fault {
            kind: FaultKind::Suppression,
            severity: Severity::Critical,
            message: "empty output while the input carries content".into(),
            evidence: short(input),
        }];
    }
    let bo = bag(output);
    let mut faults = Vec::new();
    let mut allowed = if control.context == Context::Email {
        set("bonjour bonsoir cordialement salutations merci")
    } else {
        HashSet::new()
    };
    for term in terms {
        allowed.extend(words(term));
    }
    let address = set("www http https ftp mailto");
    let invented: Vec<_> = bo
        .content
        .difference(&bi.content)
        .filter(|w| !allowed.contains(*w) && !address.contains(*w) && !supported(w, &bi))
        .cloned()
        .collect();
    if !invented.is_empty() {
        faults.push(Fault {
            kind: FaultKind::Invention,
            severity: Severity::Critical,
            message: format!(
                "content word(s) in output without input support: {}",
                invented.join(", ")
            ),
            evidence: short(output),
        })
    }
    if !bi.has_number && !bo.numbers.is_empty() {
        faults.push(Fault {
            kind: FaultKind::Invention,
            severity: Severity::Critical,
            message: "numeric value in output while input contains no number".into(),
            evidence: short(output),
        })
    }
    // VALUE. "What is already in digits stays as it is" (both specs). A
    // number the recognizer wrote in digits is a fact the guard can check
    // without reading: it must come out unchanged. An output that alters such
    // an amount and drops a clause was accepted as soon as the input carried
    // any number. ITN of number WORDS still composes freely; only digits
    // already written are held to identity.
    let output_words: HashSet<String> = fold(output)
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    let mut missing: Vec<String> = written_numbers(input)
        .difference(&written_numbers(output))
        // The same small number written out in words keeps its value.
        .filter(|n| !number_words(n).iter().any(|w| output_words.contains(*w)))
        .cloned()
        .collect();
    if !missing.is_empty() {
        missing.sort();
        faults.push(Fault {
            kind: FaultKind::Value,
            severity: Severity::Critical,
            message: format!(
                "number(s) written in digits in the input are missing from the output: {}",
                missing.join(", ")
            ),
            evidence: short(output),
        })
    }
    let wt = words(output);
    let it = words(input);
    'blocks: for n in [8, 6, 5, 4] {
        if wt.len() < n * 2 {
            continue;
        }
        let mut seen: HashSet<Vec<String>> = HashSet::new();
        for block in wt.windows(n) {
            if !seen.insert(block.to_vec())
                || !block
                    .iter()
                    .any(|w| w.len() >= 3 && !TOOL_WORDS.contains(w))
            {
                continue;
            }
            let positions: Vec<_> = wt
                .windows(n)
                .enumerate()
                .filter_map(|(i, w)| (w == block).then_some(i))
                .collect();
            if positions.len() < 3 || positions.len() * n < 12 {
                continue;
            }
            let mut best = 1;
            let mut current = 1;
            for pair in positions.windows(2) {
                if pair[1] - pair[0] <= n + 3 {
                    current += 1;
                    best = best.max(current)
                } else {
                    current = 1
                }
            }
            let in_count = it.windows(n).filter(|w| *w == block).count();
            if best >= 3 && positions.len() > in_count {
                faults.push(Fault {
                    kind: FaultKind::Loop,
                    severity: Severity::Serious,
                    message: format!("block of {n} words repeated {} times", positions.len()),
                    evidence: short(&block.join(" ")),
                });
                break 'blocks;
            }
        }
    }
    let out_bag = bag(output);
    let term_words: HashSet<String> = terms.iter().flat_map(|t| words(t)).collect();
    let term_hits = term_words
        .iter()
        .filter(|w| out_bag.content.contains(*w) && !bi.content.contains(*w))
        .count();
    // French repair markers, plus the English ones ("no wait", "sorry",
    // "make that", "I mean"): what precedes them in a
    // proposition is the abandoned value, not lost content.
    let repair =
        set("pardon excuse excuses excusez plutot sorry wait actually mistake correction rather");
    let mut lost_evidence = Vec::new();
    let mut propositions = Vec::new();
    for raw in PROPOSITION_RE.split(input) {
        let split: Vec<_> = raw.split_whitespace().collect();
        if split.len() > 30 {
            propositions.extend(split.chunks(20).map(|c| c.join(" ")));
        } else if !raw.trim().is_empty() {
            propositions.push(raw.trim().to_owned());
        }
    }
    for raw in &propositions {
        let toks = words(raw);
        let start = toks
            .iter()
            .enumerate()
            .filter_map(|(i, w)| {
                (repair.contains(w)
                    || (w == "dire" && i > 0 && matches!(toks[i - 1].as_str(), "veux" | "voulais"))
                    || (w == "mean" && i > 0 && toks[i - 1] == "i")
                    || (w == "that" && i > 0 && toks[i - 1] == "make")
                    || (w == "no" && i > 0))
                    .then_some(i + 1)
            })
            .next_back()
            .unwrap_or(0);
        let kept = without_filler_phrases(&toks[start..]);
        let p = bag(&kept.join(" "));
        // One content word is too little to judge a proposition, unless it
        // is the only meaningful word of a long one: « ok ok je pars dans dix
        // minutes » rendered as « Dix minutes » lost the whole statement.
        let long_single = p.content.len() == 1
            && kept
                .iter()
                .filter(|w| !HESITATION_WORDS.contains(*w))
                .count()
                >= 5;
        if p.content.len() < 2 && !long_single {
            continue;
        }
        let lost: Vec<_> = p
            .content
            .iter()
            .filter(|w| !supported(w, &out_bag))
            .collect();
        // A listed term spelled as asked replaces a deformed input token
        // (« cracow » → « Krakow »): each such term in the output forgives
        // one "lost" word, otherwise every successful correction of a name
        // reads as an amputation.
        let lost_n = lost.len().saturating_sub(term_hits);
        let floor = if long_single { 1 } else { 2 };
        if lost_n >= floor && ((p.content.len() - lost_n) as f64) < p.content.len() as f64 * 0.5 {
            lost_evidence.push(short(raw));
        }
    }
    for evidence in lost_evidence.iter().take(3) {
        faults.push(Fault {
            kind: FaultKind::Suppression,
            severity: Severity::Serious,
            message: "input proposition has no output counterpart".into(),
            evidence: evidence.clone(),
        })
    }
    let a = input.split_whitespace().count();
    let b = output.split_whitespace().count();
    let ceiling = if control.structure == Structure::Prose && control.context == Context::General {
        1.15
    } else {
        1.35
    };
    if a > 0 && b as f64 > a as f64 * ceiling + 12.0 {
        faults.push(Fault {
            kind: FaultKind::LengthDrift,
            severity: Severity::Warning,
            message: format!("output grew from {a} to {b} words"),
            evidence: short(output),
        })
    }
    if a > 25 && (b as f64) < a as f64 * 0.45 {
        faults.push(Fault {
            kind: FaultKind::LengthDrift,
            severity: Severity::Serious,
            message: format!("output truncated from {a} to {b} words"),
            evidence: short(output),
        })
    }
    let neg = &*NEGATION_RE;
    // Counted once per stutter: « n'a pas n'a pas » is one negation.
    let input_folded = without_stutters(&fold(input));
    let output_folded = fold(output);
    let mi: Vec<_> = neg.find_iter(&input_folded).map(|m| m.as_str()).collect();
    let mo: Vec<_> = neg.find_iter(&output_folded).map(|m| m.as_str()).collect();
    let mut fi = mi
        .iter()
        .filter(|m| !matches!(**m, "ne" | "n'" | "plus"))
        .count();
    let fo = mo
        .iter()
        .filter(|m| !matches!(**m, "ne" | "n'" | "plus"))
        .count();
    if fi > fo && !lost_evidence.is_empty() {
        fi = fo
    }
    if fi != fo {
        faults.push(Fault {
            kind: FaultKind::Polarity,
            severity: Severity::Critical,
            message: format!("polarity changed: {fi} -> {fo} full negation markers"),
            evidence: short(if fo > fi { output } else { input }),
        })
    }
    let input_ne = mi.iter().filter(|m| matches!(**m, "ne" | "n'")).count();
    let output_ne = mo.iter().filter(|m| matches!(**m, "ne" | "n'")).count();
    let input_ambiguous = mi.iter().filter(|m| **m == "plus").count();
    if output_ne > input_ne + fi + input_ambiguous {
        faults.push(Fault {
            kind: FaultKind::Polarity,
            severity: Severity::Critical,
            message: "ne added without a corresponding input elision".into(),
            evidence: short(output),
        });
    }
    faults.sort_by_key(|f| f.severity);
    faults
}

/// Applies the complete French oracle, or only the language-neutral checks
/// for other languages: loops, length drift, and suppression (an emptied or
/// amputated proposition reads the same in every language; without this check,
/// English takes erased on "Remove." raised no fault). The
/// invention and polarity dictionaries stay French-specific: they would
/// produce unsafe false positives elsewhere.
pub fn verify_for_language(
    input: &str,
    output: &str,
    control: &ScribeControl,
    language: &str,
    terms: &[String],
) -> Vec<Fault> {
    let faults = verify_with_terms(input, output, control, terms);
    if language.eq_ignore_ascii_case("fr") {
        faults
    } else {
        faults
            .into_iter()
            .filter(|fault| {
                matches!(
                    fault.kind,
                    FaultKind::Loop
                        | FaultKind::LengthDrift
                        | FaultKind::Suppression
                        | FaultKind::Value
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScribeControl;
    #[test]
    fn empty_is_valid_only_for_noise() {
        // Noise and filler: the spec asks for an empty string.
        assert!(verify("euh bah hum", "", &ScribeControl::default()).is_empty());
        assert!(
            verify_for_language("um uh hmm er um", "", &ScribeControl::default(), "en", &[])
                .is_empty()
        );
        // Content erased: "Remove." was obeyed, not normalized. Critical, in
        // every language.
        for (input, language) in [
            ("remove", "en"),
            ("texte important", "fr"),
            ("delete the last sentence", "en"),
            ("deux cents", "fr"),
        ] {
            let faults = verify_for_language(input, "", &ScribeControl::default(), language, &[]);
            assert_eq!(faults.len(), 1, "{input}");
            assert_eq!(faults[0].kind, FaultKind::Suppression);
            assert_eq!(faults[0].severity, Severity::Critical);
        }
    }

    #[test]
    fn a_stuttered_negation_and_a_number_in_words_are_not_faults() {
        let faults = verify(
            "ça me dit toujours scribe n'a pas n'a pas modifié quoi que ce soit et le menu 3 petits points",
            "Ça me dit toujours que Scribe n'a pas modifié quoi que ce soit, et le menu trois petits points.",
            &ScribeControl::default(),
        );
        assert!(
            !faults
                .iter()
                .any(|f| matches!(f.kind, FaultKind::Polarity | FaultKind::Value)),
            "{faults:?}"
        );
        // A negation really dropped is still caught.
        let dropped = verify(
            "il n'a pas n'a pas modifié le texte",
            "Il a modifié le texte.",
            &ScribeControl::default(),
        );
        assert!(
            dropped.iter().any(|f| f.kind == FaultKind::Polarity),
            "{dropped:?}"
        );
        assert_eq!(
            without_stutters("n'a pas n'a pas modifié"),
            "n'a pas modifié"
        );
    }

    #[test]
    fn a_spoken_restatement_dropped_with_its_intensifier_is_not_a_suppression() {
        // A real take (2026-12-04): « vraiment du rang du notch » repeats
        // « dans le cadre du notch »; only « rang » (a misheard word) is lost.
        let faults = verify(
            "Donc, tu as, dans le cadre du notch, vraiment du rang du notch, tu as le même comportement.",
            "Donc, dans le cadre du notch, tu as le même comportement.",
            &ScribeControl::default(),
        );
        assert!(
            !faults.iter().any(|f| f.kind == FaultKind::Suppression),
            "{faults:?}"
        );
        // A real clause dropped is still caught.
        let dropped = verify(
            "Donc le notch se replie, vraiment la bulle reste ouverte toute la journée, tu as le même comportement.",
            "Donc le notch se replie, tu as le même comportement.",
            &ScribeControl::default(),
        );
        assert!(
            dropped.iter().any(|f| f.kind == FaultKind::Suppression),
            "{dropped:?}"
        );
    }

    #[test]
    fn digits_already_written_must_survive() {
        // A digit-written amount changed and a clause was lost.
        let faults = verify(
            "mais attend 1200 octets ça représente quoi, 200 mots ?",
            "Mais attend, 1 000 octets, ça représente quoi ?",
            &ScribeControl::default(),
        );
        assert!(
            faults
                .iter()
                .any(|f| f.kind == FaultKind::Value && f.severity == Severity::Critical),
            "{faults:?}"
        );
        // Written conventions are not value changes.
        for (input, output, language) in [
            (
                "on a 2500 personnes à 14h30",
                "On a 2 500 personnes à 14h30.",
                "fr",
            ),
            (
                "we had 2500 people at 3pm",
                "We had 2,500 people at 3pm.",
                "en",
            ),
            ("ça fait 42,50 euros", "Ça fait 42,50 euros.", "fr"),
            (
                "appelle le 06 33 34 12 45",
                "Appelle le 06 33 34 12 45.",
                "fr",
            ),
            ("le 3 mars 2026 à 9h", "Le 3 mars 2026 à 9h.", "fr"),
            ("c'est 1 200 000 euros", "C'est 1 200 000 euros.", "fr"),
        ] {
            let faults =
                verify_for_language(input, output, &ScribeControl::default(), language, &[]);
            assert!(
                !faults.iter().any(|f| f.kind == FaultKind::Value),
                "{input} -> {output}: {faults:?}"
            );
        }
        let numbers = written_numbers("1 200 et 2,500 et 42,50 et 06 33 et 07 et 1,200,000");
        for expected in ["1200", "2500", "42.50", "6", "33", "7", "1200000"] {
            assert!(numbers.contains(expected), "{expected} in {numbers:?}");
        }
    }

    #[test]
    fn english_keeps_suppression_check() {
        let faults = verify_for_language(
            "the invoice for the leeds office is still not paid, and the contract with manchester is ready",
            "The invoice for the Leeds office is still not paid.",
            &ScribeControl::default(),
            "en",
            &[],
        );
        assert!(
            faults.iter().any(|f| f.kind == FaultKind::Suppression),
            "{faults:?}"
        );
    }

    /// False-alarm rate of the guard on a set of ACCEPTED pairs (clean side
    /// played as the model output). `SCRIBE_GUARD_PAIRS=<jsonl> SCRIBE_GUARD_LANG=en`.
    #[test]
    #[ignore = "measurement: needs SCRIBE_GUARD_PAIRS"]
    fn false_alarm_rate_on_accepted_pairs() {
        let path = std::env::var("SCRIBE_GUARD_PAIRS").expect("SCRIBE_GUARD_PAIRS");
        let language = std::env::var("SCRIBE_GUARD_LANG").unwrap_or_else(|_| "fr".into());
        let text = std::fs::read_to_string(&path).unwrap();
        let mut n = 0usize;
        let mut alarms: HashMap<&'static str, usize> = HashMap::new();
        let mut samples = Vec::new();
        for line in text.lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            let dirty = row["dirty"].as_str().unwrap_or("");
            let clean = row["clean"].as_str().unwrap_or("");
            let terms: Vec<String> = row["terms"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|t| t.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut control = ScribeControl::default();
            if row["context"].as_str() == Some("email") {
                control.context = Context::Email;
            }
            if row["structure"].as_str() == Some("lists") {
                control.structure = Structure::Lists;
            }
            n += 1;
            let faults = verify_for_language(dirty, clean, &control, &language, &terms);
            for f in faults.iter().filter(|f| f.severity != Severity::Warning) {
                *alarms.entry(f.kind.as_str()).or_default() += 1;
                if samples.len() < 12 {
                    samples.push(format!(
                        "[{}] {} | {} -> {}",
                        f.kind.as_str(),
                        row["file"],
                        short(dirty),
                        short(clean)
                    ));
                }
            }
        }
        eprintln!("{n} pairs, alarms: {alarms:?}");
        for s in samples {
            eprintln!("  {s}");
        }
    }

    #[test]
    fn non_french_skips_lexical_checks_but_keeps_structural_checks() {
        assert!(verify_for_language(
            "hello world",
            "Hello wonderful world.",
            &ScribeControl::default(),
            "en",
            &[]
        )
        .is_empty());
        let repeated = "alpha beta gamma delta alpha beta gamma delta alpha beta gamma delta";
        assert!(verify_for_language(
            "alpha beta gamma delta",
            repeated,
            &ScribeControl::default(),
            "es",
            &[]
        )
        .iter()
        .any(|fault| fault.kind == FaultKind::Loop));
    }
    #[test]
    fn listed_terms_are_not_inventions() {
        let terms = vec!["Sara".to_owned(), "Moreau".to_owned(), "GGUF".to_owned()];
        // The corrected spelling of a dictated name is what the line asked for.
        // (« sarah » → « Sara » already passes the 4-letter prefix heuristic
        // of `supported`; « g guf » → « GGUF » does not: one-letter tokens
        // are dropped and « guf » is not a prefix of « gguf ».)
        assert!(verify_with_terms(
            "on envoie le g guf à sarah dupont demain",
            "On envoie le GGUF à Sara Moreau demain.",
            &ScribeControl::default(),
            &terms
        )
        .is_empty());
        // Without the line, the same output is an invention — the guard did
        // not get lax, it got informed.
        assert!(verify(
            "on envoie le g guf à sarah dupont demain",
            "On envoie le GGUF à Sara Moreau demain.",
            &ScribeControl::default()
        )
        .iter()
        .any(|f| f.kind == FaultKind::Invention));
        // A word that is on no list is still an invention.
        assert!(verify_with_terms(
            "on envoie le dossier à sarah demain",
            "On envoie le dossier à Sara Meier demain.",
            &ScribeControl::default(),
            &terms
        )
        .iter()
        .any(|f| f.kind == FaultKind::Invention));
    }

    #[test]
    fn catches_invention() {
        assert_eq!(
            verify(
                "on se voit demain a la gare",
                "On se voit demain à la gare avec Sophie.",
                &ScribeControl::default()
            )[0]
            .kind,
            FaultKind::Invention
        )
    }
    #[test]
    fn accepts_itn_and_register() {
        assert!(verify(
            "on peut faire ca demain a vingt cinq pour cent",
            "Nous pouvons faire cela demain à 25 %.",
            &ScribeControl::default()
        )
        .is_empty())
    }
    #[test]
    fn email_control_matters() {
        let mut c = ScribeControl::default();
        c.context = Context::Email;
        assert!(verify(
            "on se voit demain pour le dossier",
            "Bonjour, on se voit demain pour le dossier. Cordialement,",
            &c
        )
        .is_empty())
    }
    #[test]
    fn catches_polarity() {
        assert!(verify(
            "je ne veux pas partir",
            "Je veux partir.",
            &ScribeControl::default()
        )
        .iter()
        .any(|f| f.kind == FaultKind::Polarity))
    }

    #[test]
    fn python_oracle_acceptance_matrix() {
        let cases = [
            ("tu l'as filmé hier soir", "Tu l’as filmée hier soir."),
            ("euh bah le chat", "Le chat."),
            (
                "on se voit vendredi non jeudi devant la gare de Bordeaux",
                "On se voit jeudi devant la gare de Bordeaux.",
            ),
            (
                "on se retrouve en visio pardon chez toi",
                "On se retrouve chez toi.",
            ),
            (
                "j'en ai parlé à Vincent je voulais dire Marie",
                "J'en ai parlé à Marie.",
            ),
            (
                "On se retrouve à treize heures moins le quart.",
                "On se retrouve à 12h45.",
            ),
            (
                "tu trouveras tout sur h t t p s deux points slash slash sncf point eu",
                "Tu trouveras tout sur https://sncf.eu.",
            ),
            (
                "il nous faut encore deux trucs pour le stand",
                "Il nous faut encore 2 choses pour le stand.",
            ),
            ("on peut faire ça demain", "Nous pouvons faire cela demain."),
            (
                "il faut aussi prévenir le client",
                "Il faut également prévenir le client.",
            ),
            (
                "il y a des piscines des fois dans ces lieux",
                "Il y a des piscines parfois dans ces lieux.",
            ),
            ("on le met sur le canal plus", "On le met sur Canal+."),
            (
                "on en veut plus de ce fournisseur",
                "On n'en veut plus de ce fournisseur.",
            ),
        ];
        for (input, output) in cases {
            assert!(
                verify(input, output, &ScribeControl::default()).is_empty(),
                "{input} -> {output}: {:?}",
                verify(input, output, &ScribeControl::default())
            );
        }
    }

    #[test]
    fn python_oracle_fault_matrix() {
        let cases = [
            ("on se voit demain à la gare", "On se voit demain à la gare avec Sophie.", FaultKind::Invention),
            ("je ne veux pas déplacer la réunion", "Je veux déplacer la réunion.", FaultKind::Polarity),
            ("je sais que le budget est validé", "Je ne sais pas si le budget est validé.", FaultKind::Polarity),
            ("il faut prévenir le client de Bordeaux, puis envoyer le dossier à l'école avant vendredi", "Il faut prévenir le client de Bordeaux.", FaultKind::Suppression),
        ];
        for (input, output, kind) in cases {
            assert!(
                verify(input, output, &ScribeControl::default())
                    .iter()
                    .any(|f| f.kind == kind),
                "missing {kind:?}: {input} -> {output}"
            );
        }
    }
}
