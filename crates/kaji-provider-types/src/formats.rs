pub mod anthropic;
pub mod databricks;
pub mod google;
pub mod ollama;
pub mod openai;
pub mod openai_responses;

pub mod snowflake;

use std::borrow::Cow;

/// A tool call id the target wire accepts, for a history recorded under a
/// provider with looser ids (`functions.shell:0`, an empty id, a 100-character
/// id). The same rewrite applies to a call and to its result, so the pair
/// still matches; the hash of the original id keeps two ids that differ only
/// by a refused character apart. An id the wire already accepts is unchanged.
pub fn rewrite_tool_id<'a>(
    id: &'a str,
    prefix: &str,
    accepted: impl Fn(char) -> bool,
    max_len: usize,
) -> Cow<'a, str> {
    if !id.is_empty() && id.chars().count() <= max_len && id.chars().all(&accepted) {
        return Cow::Borrowed(id);
    }
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let suffix = format!("_{hash:016x}");
    let room = max_len.saturating_sub(prefix.chars().count() + suffix.len());
    let kept: String = id
        .chars()
        .map(|c| if accepted(c) { c } else { '_' })
        .take(room)
        .collect();
    Cow::Owned(format!("{prefix}{kept}{suffix}"))
}
