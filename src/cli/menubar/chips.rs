//! A machine's core chiplets: one small cell per compile slot, from this machine's point of
//! view: filled in the accent color while it compiles this machine's work, filled in grey with
//! a hollow core while it compiles other machines' work (so the two differ by shape as well as
//! color), and a dim fill while idle. [`text`] writes them as characters (menus of plain text);
//! [`square`] draws them as a 16-pixel menu icon (Windows). macOS draws a bar instead.

/// A machine's slots: how many compile this machine's work, how many other machines' work, and how
/// many compiles outside mmrc take, of `total`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Chips {
    pub mine: u32,
    pub others: u32,
    pub outside: u32,
    pub total: u32,
}

/// What a cell shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Mine,
    Others,
    Idle,
}

/// The most cells: more slots, and a cell stands for several.
pub const MOST: u32 = 48;

impl Chips {
    /// Slots in use.
    pub fn in_use(&self) -> u32 {
        (self.mine + self.others + self.outside).min(self.total)
    }

    /// The cells, this machine's work first, then all other work, then idle.
    pub fn cells(&self) -> Vec<Cell> {
        self.cells_of(MOST)
    }

    /// The cells when there are at most `most`, a cell standing for as many slots as it must.
    fn cells_of(&self, most: u32) -> Vec<Cell> {
        let per = self.total.div_ceil(most).max(1);
        let n = self.total.div_ceil(per);
        let mine = self.mine.min(self.total).div_ceil(per);
        let others = self.in_use().div_ceil(per).saturating_sub(mine);
        (0..n)
            .map(|i| {
                if i < mine {
                    Cell::Mine
                } else if i < mine + others {
                    Cell::Others
                } else {
                    Cell::Idle
                }
            })
            .collect()
    }

    /// The image in words, for accessibility: `9 of 16 cores: 6 for this Mac, 3 for other
    /// machines`.
    pub fn description(&self) -> String {
        let mut s = format!("{} of {} cores", self.in_use(), self.total);
        let me = crate::placement::this_machine();
        let mut c = me.chars();
        let me: String = c
            .next()
            .map(|f| f.to_lowercase().chain(c).collect())
            .unwrap_or_default();
        let mut parts = Vec::new();
        if self.mine > 0 {
            parts.push(format!("{} for {me}", self.mine.min(self.total)));
        }
        if self.others > 0 {
            parts.push(format!("{} for other machines", self.others));
        }
        if self.outside > 0 {
            parts.push(format!("{} outside mmrc", self.outside));
        }
        if !parts.is_empty() {
            s.push_str(&format!(": {}", parts.join(", ")));
        }
        s
    }
}

/// The cells as characters: `▮` this machine's work, `▪` other machines', `▯` idle.
pub fn text(c: &Chips) -> String {
    c.cells()
        .into_iter()
        .map(|cell| match cell {
            Cell::Mine => '▮',
            Cell::Others => '▪',
            Cell::Idle => '▯',
        })
        .collect()
}

/// The colors [`square`] draws with, RGBA.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub mine: [u8; 4],
    pub others: [u8; 4],
    pub idle: [u8; 4],
}

/// The side of [`square`]'s icon, in pixels.
#[cfg_attr(not(windows), allow(dead_code))]
pub const SQUARE: u32 = 16;

/// The cells of `c` as a [`SQUARE`]-pixel icon, RGBA row by row: up to 16 cells in a grid of
/// four rows of four, 3 pixels a cell; this machine's and idle cells filled, other machines'
/// with a clear center pixel.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn square(c: &Chips, p: &Palette) -> Vec<u8> {
    let mut out = vec![0u8; (SQUARE * SQUARE * 4) as usize];
    for (i, cell) in c.cells_of(16).into_iter().enumerate() {
        let i = i as u32;
        let (x0, y0) = ((i % 4) * 4, (i / 4) * 4);
        let color = match cell {
            Cell::Mine => p.mine,
            Cell::Others => p.others,
            Cell::Idle => p.idle,
        };
        for y in y0..y0 + 3 {
            for x in x0..x0 + 3 {
                if cell == Cell::Others && x == x0 + 1 && y == y0 + 1 {
                    continue;
                }
                let at = ((y * SQUARE + x) * 4) as usize;
                out[at..at + 4].copy_from_slice(&color);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chips(mine: u32, others: u32, total: u32) -> Chips {
        Chips {
            mine,
            others,
            outside: 0,
            total,
        }
    }

    /// The pixels of an image as characters, a row a line: `#` drawn, `+` partly, `.` clear.
    fn art(w: u32, h: u32, px: &[u8]) -> String {
        let mut s = String::new();
        for y in 0..h {
            for x in 0..w {
                let a = px[((y * w + x) * 4 + 3) as usize];
                s.push(match a {
                    0 => '.',
                    1..=127 => '+',
                    _ => '#',
                });
            }
            s.push('\n');
        }
        s
    }

    const PAL: Palette = Palette {
        mine: [0, 0, 255, 255],
        others: [128, 128, 128, 255],
        idle: [200, 200, 200, 255],
    };

    #[test]
    fn cells_light_this_machines_work_then_others() {
        assert_eq!(text(&chips(4, 2, 14)), "▮▮▮▮▪▪▯▯▯▯▯▯▯▯");
        assert_eq!(text(&chips(0, 0, 8)), "▯▯▯▯▯▯▯▯");
        assert_eq!(text(&chips(20, 0, 8)), "▮▮▮▮▮▮▮▮");
        // 96 slots: a cell stands for two.
        let big = chips(9, 4, 96);
        assert_eq!(big.cells().len(), 48);
        assert_eq!(big.cells().iter().filter(|c| **c != Cell::Idle).count(), 7);
        let mac = crate::placement::this_machine();
        let me = format!("{}{}", mac[..1].to_lowercase(), &mac[1..]);
        assert_eq!(
            chips(4, 2, 14).description(),
            format!("6 of 14 cores: 4 for {me}, 2 for other machines")
        );
        assert_eq!(
            chips(0, 3, 16).description(),
            "3 of 16 cores: 3 for other machines"
        );
        assert_eq!(chips(0, 0, 16).description(), "0 of 16 cores");
        let busy = Chips {
            outside: 5,
            ..chips(0, 1, 8)
        };
        assert_eq!(text(&busy), "▪▪▪▪▪▪▯▯");
        assert_eq!(
            busy.description(),
            "6 of 8 cores: 1 for other machines, 5 outside mmrc"
        );
    }

    /// As a square icon: a grid of four by four, this machine's and idle cells filled, other
    /// machines' around a clear center, each in its color.
    #[test]
    fn square_icon() {
        let sq = square(&chips(2, 1, 6), &PAL);
        let drawn = art(SQUARE, SQUARE, &sq);
        let want = "\
###.###.###.###.
###.###.#.#.###.
###.###.###.###.
................
###.###.........
###.###.........
###.###.........
................
................
................
................
................
................
................
................
................
";
        assert_eq!(drawn, want, "\n{drawn}");
        let color = |x: u32, y: u32| sq[((y * SQUARE + x) * 4) as usize..][..3].to_vec();
        assert_eq!(color(1, 1), PAL.mine[..3]);
        assert_eq!(color(8, 0), PAL.others[..3]);
        assert_eq!(color(13, 1), PAL.idle[..3]);
    }
}
