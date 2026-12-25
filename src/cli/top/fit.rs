//! Text fitting for `mmrc top`: display widths (Unicode-aware), cutting with `…`, word
//! wrapping, the columns a table keeps at a width, and the one name rule for machines. Every
//! line top draws goes through here, so nothing it draws wraps or overflows by itself.

use crate::farm::book::{FarmView, Row};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::HashMap;

/// The columns `s` takes on a terminal.
pub fn width(s: &str) -> usize {
    Span::raw(s).width()
}

/// The columns `c` takes.
fn char_width(c: char) -> usize {
    let mut b = [0u8; 4];
    width(c.encode_utf8(&mut b))
}

/// Characters that show as nothing but turn the text around them, or hide in a name: a peer's
/// name with one could pass for another's, or turn the rest of its line around.
fn unseen(c: char) -> bool {
    matches!(c,
        '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}'
        | '\u{061c}' | '\u{feff}')
}

/// `s` safe to draw: escape sequences dropped, tabs to spaces (to the next multiple of 8),
/// other control characters and unseen ones as `?` (a peer's text never moves the cursor).
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    let mut col = 0usize;
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => {
                // CSI (`ESC [ … final`) or a two-character escape.
                if it.peek() == Some(&'[') {
                    it.next();
                    for d in it.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                } else {
                    it.next();
                }
            }
            '\t' => {
                let n = 8 - col % 8;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            '\r' | '\n' => {
                out.push(' ');
                col += 1;
            }
            c if c.is_control() || unseen(c) => {
                out.push('?');
                col += 1;
            }
            c => {
                out.push(c);
                col += char_width(c);
            }
        }
    }
    out
}

/// `s` in at most `w` columns, its end cut to `…` when it does not fit.
pub fn cut(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    if w == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if used + cw > w - 1 {
            break;
        }
        out.push(c);
        used += cw;
    }
    out.push('…');
    out
}

/// `s` in at most `w` columns, its middle cut to `…`: for names that differ at their end
/// (`build-eu-01`, `build-eu-02`).
pub fn cut_mid(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    if w < 5 {
        return cut(s, w);
    }
    let keep = w - 1;
    let tail_w = keep / 2;
    let head_w = keep - tail_w;
    let mut head = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if used + cw > head_w {
            break;
        }
        head.push(c);
        used += cw;
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0;
    for c in s.chars().rev() {
        let cw = char_width(c);
        if used + cw > tail_w {
            break;
        }
        tail.push(c);
        used += cw;
    }
    head.push('…');
    head.extend(tail.into_iter().rev());
    head
}

/// `s` word-wrapped to `w` columns (a word longer than a line is broken); never empty.
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in s.split(' ') {
        let ww = width(word);
        if used > 0 && used + 1 + ww <= w {
            line.push(' ');
            line.push_str(word);
            used += 1 + ww;
            continue;
        }
        if used > 0 {
            out.push(std::mem::take(&mut line));
            used = 0;
        }
        if ww <= w {
            line.push_str(word);
            used = ww;
            continue;
        }
        // A word wider than the line: hard breaks.
        for c in word.chars() {
            let cw = char_width(c);
            if used + cw > w && used > 0 {
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(c);
            used += cw;
        }
    }
    out.push(line);
    out
}

/// The columns of `spans`.
pub fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// `spans` in at most `w` columns: cut at the end to `…` (keeping each piece's style).
pub fn fit(spans: Vec<Span<'static>>, w: usize) -> Vec<Span<'static>> {
    if spans_width(&spans) <= w {
        return spans;
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut left = w.saturating_sub(1);
    let mut last = Style::new();
    for s in spans {
        if left == 0 {
            break;
        }
        last = s.style;
        let sw = s.width();
        if sw <= left {
            left -= sw;
            out.push(s);
        } else {
            let mut t = String::new();
            for c in s.content.chars() {
                let cw = char_width(c);
                if cw > left {
                    break;
                }
                t.push(c);
                left -= cw;
            }
            out.push(Span::styled(t, s.style));
            left = 0;
        }
    }
    if w > 0 {
        out.push(Span::styled("…", last));
    }
    out
}

/// `spans` as exactly `w` columns: cut, then padded with spaces (on the left when `right`).
pub fn pad(spans: Vec<Span<'static>>, w: usize, right: bool) -> Vec<Span<'static>> {
    let mut s = fit(spans, w);
    let gap = w.saturating_sub(spans_width(&s));
    if gap > 0 {
        if right {
            s.insert(0, Span::raw(" ".repeat(gap)));
        } else {
            s.push(Span::raw(" ".repeat(gap)));
        }
    }
    s
}

/// A line of `spans` fitted to `w` columns.
pub fn line(spans: Vec<Span<'static>>, w: usize) -> Line<'static> {
    Line::from(fit(spans, w))
}

/// A table column: its header, alignment, priority (lower is kept longer), and its widths: a
/// fixed column always takes `max`; an elastic one (it shrinks, with `…`) takes `max` and gives
/// way down to `min` when the columns after it need the room. Widths never depend on the cells.
#[derive(Clone, Copy, Debug)]
pub struct Col {
    pub head: &'static str,
    pub right: bool,
    pub prio: u8,
    /// 0: fixed; else the narrowest it shrinks to.
    pub min: usize,
    /// Its width: the widest an elastic column grows to.
    pub max: usize,
    /// Cut in the middle (names), not at the end.
    pub mid: bool,
}

impl Col {
    pub const fn fixed(head: &'static str, right: bool, prio: u8, width: usize) -> Col {
        Col {
            head,
            right,
            prio,
            min: 0,
            max: width,
            mid: false,
        }
    }
    pub const fn elastic(head: &'static str, prio: u8, min: usize, max: usize, mid: bool) -> Col {
        Col {
            head,
            right: false,
            prio,
            min,
            max,
            mid,
        }
    }

    /// Its width when there is room: `max`, and never narrower than its header.
    fn natural(&self) -> usize {
        self.max.max(width(self.head))
    }
}

/// The width of each column in `avail` columns with `sep` between them (`None`: dropped).
/// Columns are taken by priority at their natural width (`nat`; an elastic one's capped at its
/// `max`) until the next does not fit; that one still shows if
/// it is the first, or elastic with room for its narrowest, or (when its priority is at most
/// `squeeze`) the elastic columns already taken can give it room by shrinking toward their
/// narrowest (the least important first). Nothing after it shows: what is dropped is always
/// the least important.
pub fn fit_columns(
    cols: &[Col],
    nat: &[usize],
    avail: usize,
    sep: usize,
    squeeze: u8,
) -> Vec<Option<usize>> {
    let mut order: Vec<usize> = (0..cols.len()).collect();
    order.sort_by_key(|&i| cols[i].prio);
    let natural = |i: usize| {
        if cols[i].min > 0 {
            nat[i].min(cols[i].max).max(1)
        } else {
            nat[i]
        }
    };
    let narrowest = |i: usize| {
        if cols[i].min > 0 {
            cols[i].min.min(natural(i))
        } else {
            natural(i)
        }
    };
    let mut shown: Vec<Option<usize>> = vec![None; cols.len()];
    let mut used = 0usize;
    for (k, &i) in order.iter().enumerate() {
        let gap = if k > 0 { sep } else { 0 };
        let need = natural(i);
        if used + gap + need <= avail {
            shown[i] = Some(need);
            used += gap + need;
            continue;
        }
        if k == 0 {
            shown[i] = Some(avail.min(need));
            break;
        }
        let short = used + gap + need - avail;
        let slack: usize = order[..k]
            .iter()
            .filter_map(|&j| shown[j].map(|w| w - narrowest(j).min(w)))
            .sum();
        if cols[i].prio <= squeeze && slack >= short {
            let mut short = short;
            for &j in order[..k].iter().rev() {
                if let Some(w) = shown[j] {
                    let give = (w - narrowest(j).min(w)).min(short);
                    shown[j] = Some(w - give);
                    short -= give;
                }
            }
            shown[i] = Some(need);
            used = avail;
            continue;
        }
        let left = avail.saturating_sub(used + gap);
        if cols[i].min > 0 && left >= narrowest(i) {
            shown[i] = Some(left);
        }
        break;
    }
    shown
}

/// A table laid out at a width: each column's width (`None`: dropped). The layout depends on
/// the width alone, never on the rows; a longer cell is cut with `…`.
pub struct Table {
    pub cols: Vec<Col>,
    pub widths: Vec<Option<usize>>,
    pub sep: usize,
}

impl Table {
    /// Lay out `cols` in `avail` columns.
    pub fn new(cols: &[Col], avail: usize, sep: usize, squeeze: u8) -> Table {
        let nat: Vec<usize> = cols.iter().map(Col::natural).collect();
        Table {
            cols: cols.to_vec(),
            widths: fit_columns(cols, &nat, avail, sep, squeeze),
            sep,
        }
    }

    /// Give the room left of `avail` columns to the columns of `to`, each up to its width there,
    /// the first first.
    pub fn widen(&mut self, avail: usize, to: &[(usize, usize)]) {
        let shown = self.widths.iter().flatten().count();
        let used = self.widths.iter().flatten().sum::<usize>() + self.sep * shown.saturating_sub(1);
        let mut left = avail.saturating_sub(used);
        for (i, most) in to {
            if let Some(Some(w)) = self.widths.get_mut(*i) {
                let more = most.saturating_sub(*w).min(left);
                *w += more;
                left -= more;
            }
        }
    }

    /// Whether column `i` shows.
    pub fn shows(&self, i: usize) -> bool {
        self.widths.get(i).is_some_and(Option::is_some)
    }

    /// A row's spans: its shown cells, each padded to its column (the last one not padded
    /// on the right, so lines carry no trailing blanks).
    pub fn row(&self, cells: Vec<Vec<Span<'static>>>) -> Vec<Span<'static>> {
        let mut out: Vec<Span<'static>> = Vec::new();
        let mut first = true;
        let last = (0..self.cols.len()).rev().find(|&i| self.shows(i));
        for (i, cell) in cells.into_iter().enumerate().take(self.cols.len()) {
            let Some(w) = self.widths[i] else {
                continue;
            };
            if !first {
                out.push(Span::raw(" ".repeat(self.sep)));
            }
            first = false;
            let c = &self.cols[i];
            let cell = if c.mid && cell.len() == 1 && spans_width(&cell) > w {
                let s = &cell[0];
                vec![Span::styled(cut_mid(&s.content, w), s.style)]
            } else {
                cell
            };
            if Some(i) == last && !c.right {
                out.extend(fit(cell, w));
            } else {
                out.extend(pad(cell, w, c.right));
            }
        }
        out
    }

    /// The header's spans, in `style`.
    pub fn header(&self, style: Style) -> Vec<Span<'static>> {
        self.row(
            self.cols
                .iter()
                .map(|c| vec![Span::styled(c.head, style)])
                .collect(),
        )
    }
}

/// The one name rule for machines: a machine shows by its name in the view without the mDNS
/// `.local` suffix (or a trailing dot), everywhere top names it (its row, job origins, who
/// set a switch, which machine relays it, its states and problems). A reference by its
/// host name (`Office.local`) shows as its row's name. When two rows would show alike, both
/// keep their full names. Requests always carry the view's name.
pub struct Names {
    by_name: HashMap<String, String>,
    by_key: HashMap<String, String>,
}

/// A host name without its trailing dot and `.local` (any case).
pub fn strip_local(h: &str) -> &str {
    let t = h.trim_end_matches('.');
    match t.len().checked_sub(6).and_then(|k| Some((k, t.get(k..)?))) {
        Some((k, end)) if k > 0 && end.eq_ignore_ascii_case(".local") => &t[..k],
        _ => t,
    }
}

/// A host name as compared: lowercase, without `.local`.
fn host_key(h: &str) -> String {
    strip_local(h).to_lowercase()
}

impl Names {
    pub fn new(v: Option<&FarmView>) -> Names {
        let rows: &[Row] = v.map_or(&[], |v| &v.rows);
        let mut count: HashMap<String, usize> = HashMap::new();
        for r in rows {
            *count.entry(host_key(&r.name)).or_default() += 1;
        }
        let mut by_name = HashMap::new();
        let mut by_key = HashMap::new();
        for r in rows {
            let shown = if count[&host_key(&r.name)] > 1 {
                r.name.clone()
            } else {
                strip_local(&r.name).to_string()
            };
            by_name.insert(r.name.clone(), clean(&shown));
            by_key.entry(host_key(&r.name)).or_insert(clean(&shown));
        }
        for r in rows {
            if !r.summary.host.is_empty() {
                let shown = by_name[&r.name].clone();
                by_key.entry(host_key(&r.summary.host)).or_insert(shown);
            }
        }
        Names { by_name, by_key }
    }

    /// A row's name as shown.
    pub fn row(&self, r: &Row) -> String {
        self.machine(&r.name)
    }

    /// A machine named `n` (a row's name or a host name) as shown.
    pub fn machine(&self, n: &str) -> String {
        if let Some(s) = self.by_name.get(n) {
            return s.clone();
        }
        match self.by_key.get(&host_key(n)) {
            Some(s) => s.clone(),
            None => clean(strip_local(n)),
        }
    }

    /// An origin `machine:folder` as shown.
    pub fn origin(&self, o: &str) -> String {
        match o.split_once(':') {
            Some((m, folder)) => format!("{}:{}", self.machine(m), clean(folder)),
            None => self.text(o),
        }
    }

    /// A text (a state, a problem, a reply) as shown: its `<host>.local` words by the rule.
    pub fn text(&self, t: &str) -> String {
        let t = clean(t);
        let word = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_');
        let mut out = String::with_capacity(t.len());
        let mut rest = t.as_str();
        while !rest.is_empty() {
            let end = rest.find(|c: char| !word(c)).unwrap_or(rest.len());
            if end == 0 {
                let c = rest.chars().next().unwrap_or(' ');
                out.push(c);
                rest = &rest[c.len_utf8()..];
                continue;
            }
            let w = &rest[..end];
            let core = w.trim_end_matches('.');
            if strip_local(core).len() < core.len() {
                out.push_str(&self.machine(core));
                out.push_str(&w[core.len()..]);
            } else {
                out.push_str(w);
            }
            rest = &rest[end..];
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_count_wide_characters() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("─●"), 2);
    }

    #[test]
    fn cutting_keeps_within_the_width() {
        assert_eq!(cut("hello", 10), "hello");
        assert_eq!(cut("hello world", 6), "hello…");
        assert_eq!(cut("hello", 0), "");
        assert_eq!(cut("hello", 1), "…");
        assert_eq!(cut("日本語テキスト", 6), "日本…");
        assert!(width(&cut("日本語テキスト", 6)) <= 6);
        assert_eq!(cut_mid("build-server-eu-west-01", 13), "build-…est-01");
        assert_eq!(width(&cut_mid("build-server-eu-west-01", 13)), 13);
        assert_eq!(cut_mid("abcdefgh", 3), "ab…");
        for w in 0..12 {
            assert!(width(&cut_mid("日本語のホスト名です", w)) <= w, "{w}");
        }
    }

    #[test]
    fn wrapping_breaks_words_and_long_runs() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("", 4), [""]);
    }

    #[test]
    fn clean_drops_escapes_and_controls() {
        assert_eq!(clean("a\u{1b}[31mred\u{1b}[0m b"), "ared b");
        assert_eq!(clean("a\tb"), "a       b");
        assert_eq!(clean("x\u{7}y\nz"), "x?y z");
        assert_eq!(clean("box\u{202e}gnp.\u{200b}"), "box?gnp.?");
        assert_eq!(clean("\u{9b}31m"), "?31m", "one-byte escapes too");
    }

    #[test]
    fn spans_fit_with_an_ellipsis() {
        let s = fit(vec![Span::raw("abc"), Span::raw("defgh")], 6);
        assert_eq!(spans_width(&s), 6);
        let t: String = s.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(t, "abcde…");
        let p = pad(vec![Span::raw("ab")], 5, true);
        let t: String = p.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(t, "   ab");
    }

    #[test]
    fn columns_drop_by_priority_and_elastic_ones_shrink() {
        let cols = [
            Col::elastic("NAME", 0, 4, 20, true),
            Col::fixed("A", true, 2, 5),
            Col::fixed("B", true, 1, 5),
        ];
        let nat = [12, 5, 5];
        assert_eq!(
            fit_columns(&cols, &nat, 40, 2, 0),
            [Some(12), Some(5), Some(5)]
        );
        // NAME and B at their widest take 19; A no longer fits, and may not squeeze NAME.
        assert_eq!(
            fit_columns(&cols, &nat, 22, 2, 0),
            [Some(12), None, Some(5)]
        );
        // Allowed to, A squeezes NAME by the 4 it needs.
        assert_eq!(
            fit_columns(&cols, &nat, 22, 2, 2),
            [Some(8), Some(5), Some(5)]
        );
        // B does not fit beside NAME: NAME alone, as wide as it is.
        assert_eq!(fit_columns(&cols, &nat, 15, 2, 0), [Some(12), None, None]);
        assert_eq!(fit_columns(&cols, &nat, 3, 2, 0), [Some(3), None, None]);
        assert_eq!(fit_columns(&cols, &nat, 0, 2, 0), [Some(0), None, None]);
        // An elastic column that no longer fits at its widest takes the room left.
        let cols = [
            Col::fixed("A", true, 0, 5),
            Col::elastic("NAME", 1, 4, 20, false),
        ];
        assert_eq!(fit_columns(&cols, &[5, 12], 13, 2, 0), [Some(5), Some(6)]);
    }

    /// The room left goes to the columns named, in turn, and no line gets longer than it.
    #[test]
    fn room_left_widens_the_columns_named() {
        let cols = [
            Col::elastic("NAME", 0, 4, 10, true),
            Col::fixed("A", true, 1, 5),
            Col::elastic("STATE", 2, 4, 10, false),
        ];
        let widths = |avail| {
            let mut t = Table::new(&cols, avail, 2, 0);
            t.widen(avail, &[(0, 16), (2, 40)]);
            t.widths
        };
        assert_eq!(widths(29), [Some(10), Some(5), Some(10)]);
        assert_eq!(widths(33), [Some(14), Some(5), Some(10)]);
        assert_eq!(widths(45), [Some(16), Some(5), Some(20)]);
        assert_eq!(widths(200), [Some(16), Some(5), Some(40)]);
        // A dropped column stays dropped.
        assert_eq!(widths(18), [Some(11), Some(5), None]);
    }

    #[test]
    fn local_suffix_is_one_name() {
        assert_eq!(strip_local("node-s.local"), "node-s");
        assert_eq!(strip_local("Office.LOCAL."), "Office");
        assert_eq!(strip_local(".local"), ".local");
        assert_eq!(strip_local("box"), "box");
        assert_eq!(strip_local("é.local"), "é");
    }
}
