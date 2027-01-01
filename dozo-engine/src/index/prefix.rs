//! Share work across growing prompts in a single run. The temporary sort only moves
//! borrowed strings and physical row ordinals. No prompt or row order changes on disk.

use super::is_ident_char;

fn shared_end(left: &str, right: &str) -> usize {
    let common = left
        .bytes()
        .zip(right.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    if common == left.len() && common == right.len() {
        return common;
    }
    // A byte prefix can stop inside UTF-8, an identifier, a 128-byte token window,
    // a backslash pair, or an escape's glued term. Split only AFTER an ASCII delimiter
    // that breaks both token passes and leaves the escape scanner in its initial state.
    left.as_bytes()[..common]
        .iter()
        .rposition(|&b| b.is_ascii() && b != b'\\' && !is_ident_char(b))
        .map_or(0, |i| i + 1)
}

/// Emit each distinct prompt fragment once with all rows that contain it at that prefix.
/// Lexicographic order makes every prefix a contiguous range, including when a turn
/// branches, earlier messages are evicted, or unrelated spans separate two prompts.
pub(super) fn visit(mut prompts: Vec<(&str, u32)>, mut emit: impl FnMut(&str, &[u32])) {
    prompts.sort_unstable();
    // Open nested prefixes (first prompt, end byte). Iterative so deeply nested histories
    // cannot exhaust the stack. Each adjacent pair opens at most one new prefix.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut rows = Vec::new();
    for (i, &(text, row)) in prompts.iter().enumerate() {
        let prev = open.last().map_or(0, |&(_, len)| len);
        let next = prompts
            .get(i + 1)
            .map_or(0, |&(other, _)| shared_end(text, other));
        let suffix = &text[prev.max(next)..];
        if !suffix.is_empty() {
            emit(suffix, &[row]);
        }

        // Close only the part that the next prompt no longer shares. If it shares
        // a shorter prefix, carry that group's first row forward to the new range.
        let mut first = i;
        while let Some(&(start, end)) = open.last() {
            if end <= next {
                break;
            }
            open.pop();
            let parent = open.last().map_or(0, |&(_, len)| len);
            rows.clear();
            rows.extend(prompts[start..=i].iter().map(|&(_, row)| row));
            rows.sort_unstable();
            emit(&text[parent.max(next)..end], &rows);
            first = start;
        }
        if next > open.last().map_or(0, |&(_, len)| len) {
            open.push((first, next));
        }
    }
}
