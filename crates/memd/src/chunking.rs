//! Document chunking for long-form text
//!
//! Splits long documents into overlapping chunks to improve semantic retrieval quality.
//! Long documents (>500 tokens) dilute semantic signals; chunking preserves granularity.

use crate::text::SentenceSplitter;

/// Configuration for document chunking
#[derive(Debug, Clone)]
pub struct ChunkingConfig {
    /// Target characters per chunk (default: 1200 = ~300 tokens)
    pub chunk_size: usize,
    /// Overlap characters between chunks (default: 200 = ~50 tokens)
    pub overlap: usize,
    /// Minimum chunk size to avoid tiny chunks (default: 400 = ~100 tokens)
    pub min_chunk_size: usize,
}

impl Default for ChunkingConfig {
    fn default() -> Self {
        Self {
            chunk_size: 1200,
            overlap: 200,
            min_chunk_size: 400,
        }
    }
}

/// A single chunk from a document
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// The chunk text
    pub text: String,
    /// Byte offset in the original document
    pub start_char: usize,
    /// Byte offset (exclusive) in the original document
    pub end_char: usize,
    /// Index of this chunk (0-based)
    pub chunk_index: usize,
}

/// Text of a chunk that covers `sentences`: the source from `start` (the
/// first sentence's offset) up to `end` (the next sentence's offset, or the
/// end of the document), without trailing whitespace.
///
/// Sentences are stored trimmed, so joining them would drop the spaces and
/// line breaks between them and fuse words across sentence boundaries. Both
/// offsets are sentence starts in `text`, so they are char boundaries; if
/// they ever are not, the sentences are joined with a space instead.
fn chunk_text_from_source(
    text: &str,
    sentences: &[crate::text::Sentence],
    start: usize,
    end: usize,
) -> String {
    match text.get(start..end) {
        Some(span) if !span.trim().is_empty() => span.trim_end().to_string(),
        _ => sentences
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Split text into overlapping chunks using sentence boundaries
///
/// Strategy:
/// 1. Split text into sentences
/// 2. Group sentences into chunks of ~chunk_size characters
/// 3. Add overlap by including sentences from previous chunk
/// 4. Ensure minimum chunk size
///
/// # Arguments
/// * `text` - The document text to chunk
/// * `config` - Chunking configuration
///
/// # Returns
/// Vector of chunks. If text is shorter than chunk_size, returns single chunk.
pub fn chunk_text(text: &str, config: &ChunkingConfig) -> Vec<Chunk> {
    if text.len() <= config.chunk_size {
        return vec![Chunk {
            text: text.to_string(),
            start_char: 0,
            end_char: text.len(),
            chunk_index: 0,
        }];
    }

    let splitter = SentenceSplitter::new();
    let sentences = splitter.split(text);

    if sentences.is_empty() {
        return vec![Chunk {
            text: text.to_string(),
            start_char: 0,
            end_char: text.len(),
            chunk_index: 0,
        }];
    }

    let mut chunks = Vec::new();
    let mut current_chunk_sentences = Vec::new();
    let mut current_length = 0;
    let mut chunk_start = 0;
    let mut chunk_index = 0;

    for sentence in sentences {
        let sentence_len = sentence.text.len();

        // SPECIAL CASE: If sentence itself exceeds chunk_size, split it forcibly
        if sentence_len > config.chunk_size {
            // Finalize any current chunk first
            if current_length > 0 {
                let chunk_text = chunk_text_from_source(
                    text,
                    &current_chunk_sentences,
                    chunk_start,
                    sentence.offset,
                );
                let end_char = chunk_start + chunk_text.len();

                chunks.push(Chunk {
                    text: chunk_text,
                    start_char: chunk_start,
                    end_char,
                    chunk_index,
                });
                chunk_index += 1;

                current_chunk_sentences.clear();
                current_length = 0;
            }

            // Split the oversized sentence into byte-based chunks, but
            // never inside a multi-byte UTF-8 character: walking back
            // from the target cut until it lands on a char boundary
            // keeps `sentence.text[sent_offset..chunk_end]` panic-free
            // when the body contains characters like `§`, `→`, emoji,
            // or any non-ASCII text that happens to straddle a
            // chunk_size-aligned offset. `is_char_boundary(0)` and
            // `is_char_boundary(text.len())` are both always true so
            // the tail chunk is always emittable.
            let mut sent_offset = 0;
            while sent_offset < sentence.text.len() {
                let remaining = sentence.text.len() - sent_offset;
                let target_len = remaining.min(config.chunk_size);
                let mut chunk_end = sent_offset + target_len;
                while chunk_end > sent_offset && !sentence.text.is_char_boundary(chunk_end) {
                    chunk_end -= 1;
                }
                // `chunk_end == sent_offset` can only happen if the
                // remaining payload starts with a single character
                // wider than chunk_size — absurd for real text but
                // guard against it by taking that whole character.
                if chunk_end == sent_offset {
                    chunk_end = sent_offset
                        + sentence.text[sent_offset..]
                            .chars()
                            .next()
                            .map(char::len_utf8)
                            .unwrap_or(1);
                }

                let chunk_text = sentence.text[sent_offset..chunk_end].to_string();
                chunks.push(Chunk {
                    text: chunk_text,
                    start_char: sentence.offset + sent_offset,
                    end_char: sentence.offset + chunk_end,
                    chunk_index,
                });
                chunk_index += 1;

                sent_offset = chunk_end;
                // No overlap for forced splits - they're already at max size
            }

            // Start fresh for next sentence
            chunk_start = sentence.offset + sentence.text.len();
            continue;
        }

        // If adding this sentence would exceed chunk_size, finalize current chunk
        if current_length > 0 && current_length + sentence_len > config.chunk_size {
            // Create chunk from accumulated sentences
            let chunk_text = chunk_text_from_source(
                text,
                &current_chunk_sentences,
                chunk_start,
                sentence.offset,
            );
            let end_char = chunk_start + chunk_text.len();

            chunks.push(Chunk {
                text: chunk_text,
                start_char: chunk_start,
                end_char,
                chunk_index,
            });
            chunk_index += 1;

            // Calculate overlap: keep sentences totaling ~overlap chars
            let mut overlap_length = 0;
            let mut overlap_sentences = Vec::new();

            for sent in current_chunk_sentences.iter().rev() {
                if overlap_length + sent.text.len() <= config.overlap {
                    overlap_sentences.push(sent.clone());
                    overlap_length += sent.text.len();
                } else {
                    break;
                }
            }

            // Reverse to restore original order
            overlap_sentences.reverse();

            // Start new chunk with overlap sentences
            current_chunk_sentences = overlap_sentences;
            current_length = overlap_length;

            // Update chunk_start for new chunk
            if !current_chunk_sentences.is_empty() {
                chunk_start = current_chunk_sentences[0].offset;
            } else {
                chunk_start = sentence.offset;
            }
        }

        // Add current sentence
        current_chunk_sentences.push(sentence);
        current_length += sentence_len;
    }

    // Add final chunk if it meets minimum size or is the only chunk
    if current_length > 0 && (current_length >= config.min_chunk_size || chunks.is_empty()) {
        let chunk_text =
            chunk_text_from_source(text, &current_chunk_sentences, chunk_start, text.len());
        let end_char = chunk_start + chunk_text.len();

        chunks.push(Chunk {
            text: chunk_text,
            start_char: chunk_start,
            end_char,
            chunk_index,
        });
    } else if !chunks.is_empty() {
        // Merge too-small final chunk into the previous chunk.
        //
        // `current_chunk_sentences` may include overlap sentences that are
        // already part of the previous chunk's text — those have an offset
        // that falls before `last_chunk.end_char`. If we concatenated the
        // full list we would duplicate the overlap region. Skip overlap
        // sentences and append only the sentences that follow the previous
        // chunk's range.
        //
        // `end_char` is updated with `max()`: the overlap-only tail case
        // would otherwise shrink the previous chunk's range because the
        // last retained sentence may sit before the original chunk end.
        if let Some(last_chunk) = chunks.last_mut() {
            let new_sentences: Vec<&crate::text::Sentence> = current_chunk_sentences
                .iter()
                .filter(|s| s.offset >= last_chunk.end_char)
                .collect();

            if !new_sentences.is_empty() {
                // Append the source that follows the previous chunk, with the
                // whitespace that separates it from that chunk.
                let additional_text = match text.get(last_chunk.end_char..) {
                    Some(rest) if !rest.trim().is_empty() => rest.trim_end().to_string(),
                    _ => {
                        let joined = new_sentences
                            .iter()
                            .map(|s| s.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" ");
                        format!(" {joined}")
                    }
                };

                last_chunk.end_char += additional_text.len();
                last_chunk.text.push_str(&additional_text);
            }
        }
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_handles_short_empty_overlap_and_size_bounds() {
        let default = ChunkingConfig::default();
        assert_eq!(chunk_text("", &default)[0].text, "");
        let short = chunk_text("This is a short document.", &default);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].start_char, 0);

        // No sentence boundaries still splits oversized text.
        assert!(chunk_text(&"A".repeat(1500), &default).len() > 1);

        // Sentences split with sequential indices, overlap, and full coverage.
        let cfg = ChunkingConfig {
            chunk_size: 400,
            overlap: 80,
            min_chunk_size: 100,
        };
        let text = "The quick brown fox jumps over the lazy dog. ".repeat(60);
        let chunks = chunk_text(&text, &cfg);
        assert!(chunks.len() > 2);
        assert_eq!(chunks[0].start_char, 0);
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.chunk_index, i);
            assert!(!chunk.text.is_empty());
            if i + 1 < chunks.len() {
                assert!(
                    chunks[i + 1].start_char < chunk.end_char,
                    "chunks {i} and {} should overlap",
                    i + 1
                );
                assert!(chunk.text.len() <= cfg.chunk_size * 2);
            }
        }
    }

    #[test]
    fn chunks_preserve_exact_source_slices_whitespace_and_merged_tail_separator() {
        let mut text = String::new();
        for i in 1..=14 {
            text.push_str(&format!(
                "Step {i}: the scheduler on node alpha{i} rejects jobs above the quota.\n\
                 The second line of step {i} explains the workaround; use the debug queue.\n\n\
                 - bullet one for step {i}\n- bullet two for step {i}\n\n"
            ));
        }
        let chunks = chunk_text(
            &text,
            &ChunkingConfig {
                chunk_size: 400,
                overlap: 80,
                min_chunk_size: 100,
            },
        );
        assert!(chunks.len() > 3);
        for chunk in &chunks {
            assert_eq!(chunk.text, &text[chunk.start_char..chunk.end_char]);
            assert!(!chunk.text.contains("quota.The") && !chunk.text.contains("queue.-"));
        }
        assert!(chunks
            .iter()
            .any(|c| c.text.contains("quota.\nThe second line")));
        assert!(chunks.iter().any(|c| c.text.contains("\n- bullet two")));
        assert_eq!(chunks.last().unwrap().end_char, text.trim_end().len());

        let body = ["Sentence about the scheduler quota."; 30].join(" ");
        let tail_text = format!("{body}\n\nShort tail.");
        let tail_chunks = chunk_text(
            &tail_text,
            &ChunkingConfig {
                chunk_size: 300,
                overlap: 0,
                min_chunk_size: 100,
            },
        );
        let last = tail_chunks.last().unwrap();
        assert!(last.text.ends_with("quota.\n\nShort tail."));
        assert_eq!(last.text, &tail_text[last.start_char..last.end_char]);
    }

    #[test]
    fn merged_final_chunk_keeps_monotonic_offsets_without_duplicating_overlap() {
        let text = "Alpha beta gamma delta epsilon zeta. ".repeat(40);
        let chunks = chunk_text(
            &text,
            &ChunkingConfig {
                chunk_size: 400,
                overlap: 80,
                min_chunk_size: 150,
            },
        );
        assert!(chunks.len() >= 2);
        let last = chunks.last().unwrap();
        assert!(last.text.len() <= last.end_char.saturating_sub(last.start_char));

        let forced_merge_text = "Short one. ".repeat(60);
        let merged = chunk_text(
            &forced_merge_text,
            &ChunkingConfig {
                chunk_size: 300,
                overlap: 100,
                min_chunk_size: 500,
            },
        );
        for pair in merged.windows(2) {
            assert!(pair[1].end_char >= pair[0].end_char);
            assert!(pair[1].start_char >= pair[0].start_char);
        }
        let tail = merged.last().unwrap();
        assert!(tail.end_char > 0 && tail.end_char <= forced_merge_text.len());
    }

    #[test]
    fn forced_split_respects_multibyte_utf8_boundaries() {
        let chunk_size = 30;
        for ch in ["§", "→", "漢", "🚀"] {
            let mut text = "A".repeat(chunk_size - 1);
            text.push_str(ch);
            text.push_str(&"B".repeat(chunk_size));
            let chunks = chunk_text(
                &text,
                &ChunkingConfig {
                    chunk_size,
                    overlap: 0,
                    min_chunk_size: 5,
                },
            );
            assert!(!chunks.is_empty());
            for chunk in &chunks {
                assert!(text.is_char_boundary(chunk.start_char));
                assert!(text.is_char_boundary(chunk.end_char));
            }
            let rejoin: String = chunks.iter().map(|c| c.text.as_str()).collect();
            assert!(rejoin.contains(ch), "rejoin lost {ch}");
        }
    }
}
