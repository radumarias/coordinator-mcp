//! Finds the task that something belongs to, in everything that was ever planned.

use crate::model::{Feature, FeatureState, State, Task};

/// The lead's tasks that say any of these words, the ones that say most of them first. A word can also
/// be a file or a commit. Without words, all of them, newest first.
pub fn find<'a>(s: &'a State, lead: &str, query: &str) -> Vec<(&'a Feature, &'a Task)> {
    let trim = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    let mut words: Vec<_> = query.split_whitespace().map(trim).filter(|w| !w.is_empty()).collect();
    words.sort();
    words.dedup();
    // Shorter ones are part of many others, so they count only as whole words, when there is nothing else.
    let is_long = |w: &String| w.chars().count() > 3;
    let long = words.iter().any(is_long);
    words.retain(|w| is_long(w) || !long);
    let says = |text: &str, w: &String| {
        if long { text.contains(w) } else { text.split(|c: char| !c.is_alphanumeric()).any(|t| t == w) }
    };
    let planned = s.features.iter().rev().filter(|f| f.lead == lead && f.state != FeatureState::Draft);
    let scored = planned.flat_map(|f| f.tasks.iter().map(move |t| (f, t))).map(|(f, t)| {
        let text = everything(f, t);
        (words.iter().filter(|w| says(&text, w)).count(), f, t)
    });
    let mut found: Vec<_> = scored.filter(|(score, ..)| *score > 0 || query.trim().is_empty()).collect();
    found.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
    found.into_iter().map(|(_, f, t)| (f, t)).collect()
}

fn everything(f: &Feature, t: &Task) -> String {
    let mut all = vec![&f.title, &f.request, &t.key, &t.title, &t.instructions];
    all.extend(t.report.iter().chain(&t.merged).chain(&t.decisions).chain(&t.files));
    all.extend(t.rounds.iter().map(|r| &r.commit));
    all.extend(t.findings.iter().flat_map(|x| [&x.title, &x.detail]));
    all.iter().map(|text| text.to_lowercase()).collect::<Vec<_>>().join("\n")
}
