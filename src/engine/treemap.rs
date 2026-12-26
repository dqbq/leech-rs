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

/// Worst aspect ratio of a row of `areas` laid along `side`.
fn worst(areas: &[f64], side: f64) -> f64 {
    if areas.is_empty() || side <= 0.0 {
        return f64::INFINITY;
    }
    let sum: f64 = areas.iter().sum();
    if sum <= 0.0 {
        return f64::INFINITY;
    }
    let row_len = sum / side;
    areas
        .iter()
        .map(|a| {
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
/// rect per input, in input order. Zero-size inputs get an empty rect.
pub fn squarify(sizes: &[f64], area: Rect) -> Vec<Rect> {
    let mut out = vec![Rect::new(area.x, area.y, 0.0, 0.0); sizes.len()];
    let total: f64 = sizes.iter().filter(|s| **s > 0.0).sum();
    if total <= 0.0 || area.w <= 0.0 || area.h <= 0.0 {
        return out;
    }
    let scale = area.area() / total;
    // Indices of positive entries, in input order.
    let items: Vec<(usize, f64)> = sizes
        .iter()
        .enumerate()
        .filter(|(_, s)| **s > 0.0)
        .map(|(i, s)| (i, s * scale))
        .collect();
    layout(&items, area, &mut out);
    out
}

fn layout(items: &[(usize, f64)], area: Rect, out: &mut [Rect]) {
    if items.is_empty() || area.w <= 0.0 || area.h <= 0.0 {
        return;
    }
    if items.len() == 1 {
        out[items[0].0] = area;
        return;
    }
    let side = area.w.min(area.h);
    // Grow the first row while it improves the worst aspect ratio.
    let mut row_len = 1;
    let mut row_areas: Vec<f64> = vec![items[0].1];
    while row_len < items.len() {
        let mut trial = row_areas.clone();
        trial.push(items[row_len].1);
        if worst(&trial, side) <= worst(&row_areas, side) {
            row_areas = trial;
            row_len += 1;
        } else {
            break;
        }
    }
    let row_sum: f64 = row_areas.iter().sum();
    let (row_rect, rest) = if area.w >= area.h {
        // Row is a vertical strip on the left.
        let strip_w = row_sum / area.h;
        (
            Rect::new(area.x, area.y, strip_w, area.h),
            Rect::new(area.x + strip_w, area.y, area.w - strip_w, area.h),
        )
    } else {
        // Row is a horizontal strip on top.
        let strip_h = row_sum / area.w;
        (
            Rect::new(area.x, area.y, area.w, strip_h),
            Rect::new(area.x, area.y + strip_h, area.w, area.h - strip_h),
        )
    };
    // Place the row's items along the strip.
    let mut cursor = if area.w >= area.h {
        row_rect.y
    } else {
        row_rect.x
    };
    for (idx, item_area) in &items[..row_len] {
        if area.w >= area.h {
            let h = item_area / row_rect.w;
            out[*idx] = Rect::new(row_rect.x, cursor, row_rect.w, h);
            cursor += h;
        } else {
            let w = item_area / row_rect.h;
            out[*idx] = Rect::new(cursor, row_rect.y, w, row_rect.h);
            cursor += w;
        }
    }
    layout(&items[row_len..], rest, out);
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
    fn zero_and_empty_inputs() {
        let area = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert!(squarify(&[], area).is_empty());
        let rects = squarify(&[0.0, 10.0, 0.0], area);
        assert_eq!(rects[0].area(), 0.0);
        assert!((rects[1].area() - area.area()).abs() < 0.01);
        assert_eq!(rects[2].area(), 0.0);
    }
}
