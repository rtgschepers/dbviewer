//! fzf-style fuzzy matcher. SHARED CONTRACT (signatures).

fn lower_char(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn boundary(chars: &[(usize, char)], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let p = chars[idx - 1].1;
    let c = chars[idx].1;
    matches!(p, '_' | '.' | '-' | ' ' | '/') || (p.is_lowercase() && c.is_uppercase())
}

/// Scores `query` against `text` (case-insensitive subsequence match, bonuses for word starts,
/// consecutive runs and prefix). Returns None when `query` does not match. Positions are byte
/// offsets into `text` of the matched characters. An empty query matches everything with score 0.
pub fn score(query: &str, text: &str) -> Option<(f64, Vec<usize>)> {
    let q: Vec<char> = query.trim().chars().map(lower_char).collect();
    if q.is_empty() {
        return Some((0.0, vec![]));
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let lower: Vec<char> = chars.iter().map(|&(_, c)| lower_char(c)).collect();
    let len_penalty = chars.len() as f64 * 0.1;

    // substring fast path scores best
    if q.len() <= lower.len() {
        if let Some(start) = (0..=lower.len() - q.len()).find(|&i| lower[i..i + q.len()] == q[..]) {
            let pos: Vec<usize> = (start..start + q.len()).map(|i| chars[i].0).collect();
            let mut s = 100.0 + q.len() as f64 * 10.0;
            if start == 0 {
                s += 40.0;
            } else if boundary(&chars, start) {
                s += 20.0;
            }
            if lower.len() == q.len() {
                s += 60.0;
            }
            return Some((s - len_penalty, pos));
        }
    }

    let mut pos = Vec::with_capacity(q.len());
    let mut s = 0.0;
    let mut qi = 0;
    let mut prev: Option<usize> = None;
    for (i, &c) in lower.iter().enumerate() {
        if qi >= q.len() {
            break;
        }
        if c != q[qi] {
            continue;
        }
        let mut pts = 10.0;
        if prev.is_some_and(|p| p + 1 == i) {
            pts += 15.0;
        }
        if boundary(&chars, i) {
            pts += 12.0;
        }
        if let Some(p) = prev {
            pts -= (i - p) as f64 * 0.2;
        }
        s += pts;
        pos.push(chars[i].0);
        prev = Some(i);
        qi += 1;
    }
    if qi < q.len() {
        return None;
    }
    Some((s - len_penalty, pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoring() {
        assert!(score("xyz", "sales_order").is_none());
        let (exact, _) = score("order", "order").unwrap();
        let (sub, pos) = score("order", "sales_order").unwrap();
        assert!(exact > sub);
        assert_eq!(pos, vec![6, 7, 8, 9, 10]);
        let (fz, pos) = score("so", "sales_order").unwrap();
        assert!(fz > 0.0);
        assert_eq!(pos, vec![0, 6]);
        assert_eq!(score("", "abc").unwrap().0, 0.0);
        let (_, p) = score("é", "café").unwrap();
        assert_eq!(p, vec![3]);
    }
}
