//! Content-identity helpers for writer-driven supersession.
//!
//! This module owns the canonicalization step consumed by
//! `PersistentStore::add_chunk_with_lifecycle` and the conflict-aware
//! add path (Track D) that rewrites near-duplicates into explicit
//! supersession edges.
//!
//! Two layers are exposed:
//! - `canonicalize_text` — unconditional trim + lowercase + collapse
//!   internal whitespace. Used for prose-shaped chunks and as the basis
//!   for the trigram set.
//! - `canonicalize_for_type` — chunk-type-aware variant. For
//!   `ChunkType::Code` we preserve case (identifiers are case-sensitive)
//!   while still trimming + collapsing whitespace; everything else
//!   delegates to `canonicalize_text`.
//!
//! `is_near_duplicate(a, b, threshold)` reports whether two strings share
//! at least `threshold` of their **padded char-trigrams** (Jaccard) over
//! a lowercased view of each input. Padding follows the `pg_trgm`
//! convention (two leading + one trailing space) so that very short
//! inputs still produce distinguishing trigrams — without padding,
//! `"a"` vs `"b"` would both yield empty sets and be reported as
//! identical. Iterating over `chars()` rather than raw bytes keeps the
//! similarity Unicode-semantic for non-ASCII text.

use crate::types::ChunkType;
use std::collections::HashSet;

/// Lowercase and collapse internal whitespace runs to a single space.
/// Empty / whitespace-only input returns an empty string. (`split_whitespace`
/// implicitly trims, so no separate `.trim()` is needed.)
pub(crate) fn canonicalize_text(s: &str) -> String {
    s.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Chunk-type-aware canonical form. Code chunks preserve case so that
/// identifiers like `fn Foo()` and `fn foo()` collide correctly under the
/// dedup index; other types fall through to `canonicalize_text`.
pub(crate) fn canonicalize_for_type(text: &str, kind: ChunkType) -> String {
    match kind {
        ChunkType::Code => text.split_whitespace().collect::<Vec<_>>().join(" "),
        _ => canonicalize_text(text),
    }
}

/// Returns `true` when `a` and `b` share at least `threshold` of their
/// padded char-trigrams (Jaccard similarity over a lowercased view of
/// each input). Threshold range is the caller's responsibility; this fn
/// does not validate. Used by Track D's `supersede_near_duplicates`
/// flow.
pub(crate) fn is_near_duplicate(a: &str, b: &str, threshold: f32) -> bool {
    jaccard_trigram(a, b) >= threshold
}

/// Public wrapper exposing the underlying similarity score for callers
/// that need to sort or report the value alongside a candidate (e.g.
/// `memory.find_near_duplicates` in D5).
pub(crate) fn jaccard_trigram_score(a: &str, b: &str) -> f32 {
    jaccard_trigram(a, b)
}

fn jaccard_trigram(a: &str, b: &str) -> f32 {
    let ta = trigram_set(a);
    let tb = trigram_set(b);
    // Both empty implies both inputs were empty after lowercasing — treat
    // as identical so the dedup path doesn't NaN. Two distinct non-empty
    // inputs always have non-empty trigram sets after padding.
    if ta.is_empty() && tb.is_empty() {
        return 1.0;
    }
    let inter = ta.intersection(&tb).count() as f32;
    let union = ta.union(&tb).count() as f32;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// Build the `pg_trgm`-style padded char-trigram set for `s`. Padding
/// (`"  " + s + " "`) ensures any non-empty, non-whitespace input
/// produces at least two distinct trigrams (e.g. `"a"` → `"  a"` and
/// `" a "`), so `"a"` and `"b"` no longer collide on an empty set. A
/// pure-whitespace input collapses to a single shared `"   "` trigram —
/// still distinguishing it from non-whitespace inputs. Iterating over
/// `chars()` keeps the result Unicode-semantic rather than
/// byte-dependent.
fn trigram_set(s: &str) -> HashSet<[char; 3]> {
    let lower: Vec<char> = s.to_lowercase().chars().collect();
    if lower.is_empty() {
        return HashSet::new();
    }
    let mut padded: Vec<char> = Vec::with_capacity(lower.len() + 3);
    padded.push(' ');
    padded.push(' ');
    padded.extend(lower);
    padded.push(' ');
    let mut out = HashSet::with_capacity(padded.len().saturating_sub(2));
    for w in padded.windows(3) {
        out.insert([w[0], w[1], w[2]]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_handles_whitespace_case_and_code_chunks() {
        assert_eq!(
            canonicalize_for_type("  Hello   World\n", ChunkType::Doc),
            "hello world"
        );
        assert_eq!(canonicalize_for_type("   \t\n ", ChunkType::Doc), "");
        assert_eq!(
            canonicalize_text("Release\tfreeze\nbegins Thursday."),
            canonicalize_text("  release freeze begins thursday. ")
        );
        // Code chunks preserve case-sensitive identifiers while collapsing whitespace.
        assert_eq!(
            canonicalize_for_type("  fn   Foo()\n", ChunkType::Code),
            "fn Foo()"
        );
        assert_ne!(
            canonicalize_for_type("fn Foo()", ChunkType::Code),
            canonicalize_for_type("fn foo()", ChunkType::Code)
        );
    }

    #[test]
    fn trigram_near_duplicate_handles_thresholds_short_inputs_and_unicode() {
        assert!((jaccard_trigram_score("hello world", "hello world") - 1.0).abs() < 1e-6);
        assert!((jaccard_trigram_score("", "") - 1.0).abs() < 1e-6);
        assert!(is_near_duplicate(
            "Release freeze begins Thursday.",
            "Release freeze begins on Thursday.",
            0.85
        ));
        assert!(!is_near_duplicate(
            "Release freeze begins Thursday.",
            "Release LOCK begins Thursday.",
            0.92
        ));
        assert!(!is_near_duplicate("a", "b", 0.5));
        assert!(is_near_duplicate("a", "a", 0.99));
        assert!(!is_near_duplicate("é", "e", 0.5));
        let s = jaccard_trigram_score("漢字仮", "漢字語");
        assert!((0.0..0.6).contains(&s), "expected ~0.33, got {s}");
    }
}
