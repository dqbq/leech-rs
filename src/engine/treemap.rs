//! Squarified treemap layout, in the spirit of upstream `map.blood`:
//! split an area into one rectangle per size, each as close to a square
//! as possible, preserving input order.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    pub fn area(&self) -> f64 {
        self.w.max(0.0) * self.h.max(0.0)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Worst aspect ratio of a row of items laid along `side`.
fn worst(items: &[(usize, f64)], side: f64) -> f64 {
    if items.is_empty() || side <= 0.0 {
        return f64::INFINITY;
    }
    let sum: f64 = items.iter().map(|item| item.1).sum();
    if sum <= 0.0 {
        return f64::INFINITY;
    }
    let row_len = sum / side;
    items
        .iter()
        .map(|(_, a)| {
            let other = if row_len > 0.0 { a / row_len } else { 0.0 };
            if other <= 0.0 || row_len <= 0.0 {
                f64::INFINITY
            } else {
                (row_len / other).max(other / row_len)
            }
        })
        .fold(0.0, f64::max)
}

/// Lay out `sizes` (any non-negative weights) inside `area`, returning one
/// rect per input, in input order. Zero, negative and non-finite
/// (NaN/infinite) sizes are rejected: they get an empty rect and take
/// no share. A non-finite or empty `area` lays out nothing. The row
/// walk is iterative (upstream `squarify` is a loop, not recursion),
/// so a long size list cannot overflow the stack.
pub fn squarify(sizes: &[f64], area: Rect) -> Vec<Rect> {
    let origin = Rect::new(
        if area.x.is_finite() { area.x } else { 0.0 },
        if area.y.is_finite() { area.y } else { 0.0 },
        0.0,
        0.0,
    );
    let mut out = vec![origin; sizes.len()];
    if !area.x.is_finite()
        || !area.y.is_finite()
        || !area.w.is_finite()
        || !area.h.is_finite()
        || area.w <= 0.0
        || area.h <= 0.0
    {
        return out;
    }
    let total: f64 = sizes
        .iter()
        .filter(|s| s.is_finite() && **s > 0.0)
        .sum();
    if !total.is_finite() || total <= 0.0 {
        return out;
    }
    let scale = area.area() / total;
    if !scale.is_finite() || scale <= 0.0 {
        return out;
    }
    // Indices of positive finite entries, in input order, scaled to
    // square points. A size so small its scaled area underflows to
    // zero is dropped like a zero size.
    let items: Vec<(usize, f64)> = sizes
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_finite() && **s > 0.0)
        .map(|(i, s)| (i, s * scale))
        .filter(|(_, scaled)| scaled.is_finite() && *scaled > 0.0)
        .collect();
    layout(&items, area, &mut out);
    out
}

fn layout(items: &[(usize, f64)], area: Rect, out: &mut [Rect]) {
    let mut rest = area;
    let mut start = 0;
    while start < items.len() && rest.w > 0.0 && rest.h > 0.0 {
        if items.len() - start == 1 {
            out[items[start].0] = rest;
            break;
        }
        let side = rest.w.min(rest.h);
        // Grow the row while it improves the worst aspect ratio.
        // Areas are read from the item slice; no trial row is cloned.
        let mut end = start + 1;
        while end < items.len()
            && worst(&items[start..end + 1], side) <= worst(&items[start..end], side)
        {
            end += 1;
        }
        let row_sum: f64 = items[start..end].iter().map(|item| item.1).sum();
        let (row_rect, next) = if rest.w >= rest.h {
            // Row is a vertical strip on the left.
            let strip_w = (row_sum / rest.h).min(rest.w);
            (
                Rect::new(rest.x, rest.y, strip_w, rest.h),
                Rect::new(rest.x + strip_w, rest.y, rest.w - strip_w, rest.h),
            )
        } else {
            // Row is a horizontal strip on top.
            let strip_h = (row_sum / rest.w).min(rest.h);
            (
                Rect::new(rest.x, rest.y, rest.w, strip_h),
                Rect::new(rest.x, rest.y + strip_h, rest.w, rest.h - strip_h),
            )
        };
        // Place the row's items along the strip.
        let mut cursor = if rest.w >= rest.h {
            row_rect.y
        } else {
            row_rect.x
        };
        for (idx, item_area) in &items[start..end] {
            if rest.w >= rest.h {
                let h = if row_rect.w > 0.0 {
                    item_area / row_rect.w
                } else {
                    0.0
                };
                out[*idx] = Rect::new(row_rect.x, cursor, row_rect.w, h);
                cursor += h;
            } else {
                let w = if row_rect.h > 0.0 {
                    item_area / row_rect.h
                } else {
                    0.0
                };
                out[*idx] = Rect::new(cursor, row_rect.y, w, row_rect.h);
                cursor += w;
            }
        }
        rest = next;
        start = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total_area(rects: &[Rect]) -> f64 {
        rects.iter().map(|r| r.area()).sum()
    }

    #[test]
    fn area_is_conserved_and_proportional() {
        let sizes = [50.0, 25.0, 12.5, 12.5];
        let area = Rect::new(0.0, 0.0, 400.0, 300.0);
        let rects = squarify(&sizes, area);
        assert_eq!(rects.len(), 4);
        assert!((total_area(&rects) - area.area()).abs() < 0.01);
        for (rect, size) in rects.iter().zip(sizes.iter()) {
            let expect = area.area() * size / 100.0;
            assert!((rect.area() - expect).abs() < 0.01, "{rect:?} vs {expect}");
        }
    }

    #[test]
    fn rects_stay_inside_and_do_not_overlap() {
        let sizes: Vec<f64> = (1..=40).map(|i| (41 - i) as f64).collect();
        let area = Rect::new(10.0, 20.0, 800.0, 500.0);
        let rects = squarify(&sizes, area);
        for r in &rects {
            assert!(r.x >= area.x - 0.01 && r.y >= area.y - 0.01);
            assert!(r.x + r.w <= area.x + area.w + 0.01);
            assert!(r.y + r.h <= area.y + area.h + 0.01);
        }
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let (a, b) = (rects[i], rects[j]);
                let overlap_x = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let overlap_y = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(
                    overlap_x <= 0.01 || overlap_y <= 0.01,
                    "overlap {i} {j}: {a:?} {b:?}"
                );
            }
        }
    }

    #[test]
    fn non_finite_sizes_and_area_are_rejected() {
        let area = Rect::new(0.0, 0.0, 100.0, 100.0);
        let rects = squarify(&[f64::NAN, 10.0, f64::INFINITY, -5.0, 10.0], area);
        assert_eq!(rects[0].area(), 0.0);
        assert_eq!(rects[2].area(), 0.0);
        assert_eq!(rects[3].area(), 0.0);
        assert!((rects[1].area() - area.area() / 2.0).abs() < 0.01);
        assert!((rects[4].area() - area.area() / 2.0).abs() < 0.01);
        for bad in [
            Rect::new(f64::NAN, 0.0, 100.0, 100.0),
            Rect::new(0.0, 0.0, f64::INFINITY, 100.0),
            Rect::new(0.0, 0.0, 100.0, f64::NAN),
        ] {
            let rects = squarify(&[1.0, 1.0], bad);
            assert!(rects.iter().all(|r| r.area() == 0.0));
            assert!(rects
                .iter()
                .all(|r| r.x.is_finite() && r.y.is_finite()));
        }
        // A long list lays out iteratively, area conserved.
        let sizes = vec![1.0; 5_000];
        let rects = squarify(&sizes, area);
        assert!((total_area(&rects) - area.area()).abs() < 1.0);
    }

    #[test]
    fn zero_and_empty_inputs() {
        let area = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert!(squarify(&[], area).is_empty());
        let rects = squarify(&[0.0, 10.0, 0.0], area);
        assert_eq!(rects[0].area(), 0.0);
        assert!((rects[1].area() - area.area()).abs() < 0.01);
        assert_eq!(rects[2].area(), 0.0);
    }
}
