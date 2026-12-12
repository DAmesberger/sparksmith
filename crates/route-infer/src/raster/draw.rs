//! Scan-converting the three model primitives (disc, capsule, even-odd
//! polygon) and 1-px lines into a `w × h` grid. A pixel `(row i, col j)` is
//! covered when its centre `(j + 0.5, i + 0.5)` lies inside the shape. Every
//! routine calls `put(index)` once per covered pixel and returns how many
//! pixels it covered, so callers decide what "drawing" means (set a mask
//! byte, write a direction, …). Discs and capsules thinner than a pixel are
//! drawn at least one pixel wide so thin copper never disappears.

/// Smallest radius drawn, px.
pub const MIN_RADIUS: f64 = 0.5;

/// Canvas size.
#[derive(Clone, Copy, Debug)]
pub struct Grid {
    pub w: usize,
    pub h: usize,
}

impl Grid {
    /// Fill columns whose centres lie in `[x0, x1]` on row `i`.
    #[inline]
    fn span(&self, i: usize, x0: f64, x1: f64, put: &mut impl FnMut(usize)) -> usize {
        if x1.partial_cmp(&x0).is_none_or(std::cmp::Ordering::is_lt) {
            return 0;
        }
        let j0 = (x0 - 0.5).ceil().max(0.0);
        let j1 = (x1 - 0.5).floor().min(self.w as f64 - 1.0);
        if j1 < j0 {
            return 0;
        }
        let (j0, j1) = (j0 as usize, j1 as usize);
        let base = i * self.w;
        for j in j0..=j1 {
            put(base + j);
        }
        j1 - j0 + 1
    }

    /// Rows whose centres lie in `[y0, y1]`.
    #[inline]
    fn rows(&self, y0: f64, y1: f64) -> std::ops::Range<usize> {
        let i0 = (y0 - 0.5).ceil().max(0.0);
        let i1 = (y1 - 0.5).floor().min(self.h as f64 - 1.0);
        if i1.partial_cmp(&i0).is_none_or(std::cmp::Ordering::is_lt) {
            return 0..0;
        }
        i0 as usize..i1 as usize + 1
    }

    /// Disc.
    pub fn disc(&self, cx: f64, cy: f64, r: f64, put: &mut impl FnMut(usize)) -> usize {
        let r = r.max(MIN_RADIUS);
        let mut n = 0;
        for i in self.rows(cy - r, cy + r) {
            let dy = i as f64 + 0.5 - cy;
            let half = (r * r - dy * dy).max(0.0).sqrt();
            n += self.span(i, cx - half, cx + half, put);
        }
        n
    }

    /// Segment `a–b` with round caps, radius `r`.
    pub fn capsule(
        &self,
        a: (f64, f64),
        b: (f64, f64),
        r: f64,
        put: &mut impl FnMut(usize),
    ) -> usize {
        let r = r.max(MIN_RADIUS);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = dx.hypot(dy);
        if len < 1e-9 {
            return self.disc(a.0, a.1, r, put);
        }
        let (ux, uy) = (dx / len, dy / len);
        let mut n = 0;
        for i in self.rows(a.1.min(b.1) - r, a.1.max(b.1) + r) {
            let y = i as f64 + 0.5;
            let mut lo = f64::INFINITY;
            let mut hi = f64::NEG_INFINITY;
            for c in [a, b] {
                let ddy = y - c.1;
                if ddy.abs() <= r {
                    let half = (r * r - ddy * ddy).sqrt();
                    lo = lo.min(c.0 - half);
                    hi = hi.max(c.0 + half);
                }
            }
            // Band: 0 ≤ (p−a)·u ≤ len and |(p−a)·n| ≤ r with n = (−uy, ux).
            let ry = y - a.1;
            if let Some((l1, h1)) = linear(ux, ry * uy, 0.0, len)
                && let Some((l2, h2)) = linear(-uy, ry * ux, -r, r)
            {
                let (l, h) = (l1.max(l2), h1.min(h2));
                if l <= h {
                    lo = lo.min(a.0 + l);
                    hi = hi.max(a.0 + h);
                }
            }
            n += self.span(i, lo, hi, put);
        }
        n
    }

    /// Even-odd polygon from rings of pixel coordinates.
    pub fn polygon(
        &self,
        rings: &[Vec<(f64, f64)>],
        scratch: &mut PolyScratch,
        put: &mut impl FnMut(usize),
    ) -> usize {
        let edges = &mut scratch.edges;
        edges.clear();
        let (mut ymin, mut ymax) = (f64::INFINITY, f64::NEG_INFINITY);
        for ring in rings {
            let Some(&last) = ring.last() else { continue };
            let mut p = last;
            for &q in ring {
                if p.1 != q.1 {
                    let (top, bot) = if p.1 < q.1 { (p, q) } else { (q, p) };
                    let slope = (bot.0 - top.0) / (bot.1 - top.1);
                    edges.push(Edge {
                        y0: top.1,
                        y1: bot.1,
                        x0: top.0,
                        slope,
                    });
                    ymin = ymin.min(top.1);
                    ymax = ymax.max(bot.1);
                }
                p = q;
            }
        }
        let rows = self.rows(ymin, ymax);
        if rows.is_empty() {
            return 0;
        }
        edges.sort_by(|a, b| a.y0.total_cmp(&b.y0));
        let active = &mut scratch.active;
        let xs = &mut scratch.xs;
        active.clear();
        let mut next = 0;
        let mut n = 0;
        for i in rows {
            let y = i as f64 + 0.5;
            while next < edges.len() && edges[next].y0 <= y {
                active.push(next);
                next += 1;
            }
            active.retain(|&e| edges[e].y1 > y);
            xs.clear();
            for &e in active.iter() {
                let ed = &edges[e];
                if ed.y0 <= y {
                    xs.push(ed.x0 + (y - ed.y0) * ed.slope);
                }
            }
            xs.sort_by(f64::total_cmp);
            for pair in xs.chunks_exact(2) {
                n += self.span(i, pair[0], pair[1], put);
            }
        }
        n
    }

    /// 1-px line (DDA) clipped to the grid.
    pub fn line(&self, a: (f64, f64), b: (f64, f64), put: &mut impl FnMut(usize)) -> usize {
        let Some((a, b)) = clip(a, b, self.w as f64, self.h as f64) else {
            return 0;
        };
        let steps = (b.0 - a.0).abs().max((b.1 - a.1).abs()).ceil().max(1.0);
        if steps > 1e6 {
            return 0;
        }
        let steps = steps as usize;
        let mut n = 0;
        let mut last = usize::MAX;
        for k in 0..=steps {
            let t = k as f64 / steps as f64;
            let x = a.0 + (b.0 - a.0) * t;
            let y = a.1 + (b.1 - a.1) * t;
            let (j, i) = (x.floor(), y.floor());
            if j >= 0.0 && i >= 0.0 && (j as usize) < self.w && (i as usize) < self.h {
                let idx = i as usize * self.w + j as usize;
                if idx != last {
                    put(idx);
                    n += 1;
                    last = idx;
                }
            }
        }
        n
    }

    /// Pixel index containing a point, if on the grid.
    pub fn index_of(&self, x: f64, y: f64) -> Option<usize> {
        (x >= 0.0 && y >= 0.0 && x < self.w as f64 && y < self.h as f64)
            .then(|| y as usize * self.w + x as usize)
    }
}

/// Solve `lo ≤ k·x + c ≤ hi` for x.
#[inline]
fn linear(k: f64, c: f64, lo: f64, hi: f64) -> Option<(f64, f64)> {
    if k.abs() < 1e-12 {
        return (c >= lo && c <= hi).then_some((f64::NEG_INFINITY, f64::INFINITY));
    }
    let (x0, x1) = ((lo - c) / k, (hi - c) / k);
    Some(if x0 <= x1 { (x0, x1) } else { (x1, x0) })
}

/// Liang–Barsky clip of a segment to `[0, w] × [0, h]`.
fn clip(a: (f64, f64), b: (f64, f64), w: f64, h: f64) -> Option<((f64, f64), (f64, f64))> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for (p, q) in [(-dx, a.0), (dx, w - a.0), (-dy, a.1), (dy, h - a.1)] {
        if p.abs() < 1e-12 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
        }
    }
    if t0 > t1 || !t0.is_finite() || !t1.is_finite() {
        return None;
    }
    Some((
        (a.0 + dx * t0, a.1 + dy * t0),
        (a.0 + dx * t1, a.1 + dy * t1),
    ))
}

#[derive(Clone, Copy)]
struct Edge {
    y0: f64,
    y1: f64,
    x0: f64,
    slope: f64,
}

/// Reusable buffers for polygon filling.
#[derive(Default)]
pub struct PolyScratch {
    edges: Vec<Edge>,
    active: Vec<usize>,
    xs: Vec<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(f: impl FnOnce(&Grid, &mut dyn FnMut(usize)) -> usize) -> (usize, Vec<u8>) {
        let g = Grid { w: 20, h: 20 };
        let mut m = vec![0u8; 400];
        let mut put = |i: usize| m[i] = 1;
        let n = f(&g, &mut put);
        (n, m)
    }

    #[test]
    fn disc_area_and_clipping() {
        let (n, _) = count(|g, p| g.disc(10.0, 10.0, 5.0, &mut |i| p(i)));
        assert!((n as f64 - std::f64::consts::PI * 25.0).abs() < 8.0, "{n}");
        let (n, _) = count(|g, p| g.disc(-100.0, 10.0, 5.0, &mut |i| p(i)));
        assert_eq!(n, 0);
        let (n, _) = count(|g, p| g.disc(0.0, 0.0, 3.0, &mut |i| p(i)));
        assert!(n > 4 && n < 10);
    }

    #[test]
    fn capsule_matches_brute_force() {
        for (a, b, r) in [
            ((2.0, 3.0), (17.0, 11.0), 1.3),
            ((5.0, 5.0), (5.0, 15.0), 0.2),
            ((3.0, 16.0), (15.5, 2.2), 2.5),
        ] {
            let (_, m) = count(|g, p| g.capsule(a, b, r, &mut |i| p(i)));
            let r: f64 = f64::max(r, MIN_RADIUS);
            for i in 0..20 {
                for j in 0..20 {
                    let (x, y) = (j as f64 + 0.5, i as f64 + 0.5);
                    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                    let t =
                        (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                    let d = (x - a.0 - t * dx).hypot(y - a.1 - t * dy);
                    if (d - r).abs() > 1e-6 {
                        assert_eq!(m[i * 20 + j] == 1, d < r, "pixel {i},{j} d={d}");
                    }
                }
            }
        }
    }

    #[test]
    fn polygon_even_odd_hole() {
        let outer = vec![(2.0, 2.0), (18.0, 2.0), (18.0, 18.0), (2.0, 18.0)];
        let hole = vec![(6.0, 6.0), (14.0, 6.0), (14.0, 14.0), (6.0, 14.0)];
        let mut s = PolyScratch::default();
        let (n, m) = count(|g, p| g.polygon(&[outer, hole], &mut s, &mut |i| p(i)));
        assert_eq!(n, 16 * 16 - 8 * 8);
        assert_eq!(m[10 * 20 + 10], 0);
        assert_eq!(m[3 * 20 + 3], 1);
    }

    #[test]
    fn line_is_clipped_and_connected() {
        let (n, m) = count(|g, p| g.line((-10.0, 0.5), (30.0, 0.5), &mut |i| p(i)));
        assert_eq!(n, 20);
        assert!(m[..20].iter().all(|&v| v == 1));
        let (n, _) = count(|g, p| g.line((-10.0, -10.0), (-1.0, -5.0), &mut |i| p(i)));
        assert_eq!(n, 0);
    }
}
