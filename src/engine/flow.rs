//! Animation state: tile glide, liquid spring and waves, the
//! shown-total ease and the 3D spread, ported from upstream
//! `app.blood` (`App.advance`), `map.blood` (`Cell.flow` /
//! `Cell.splash`) and `flow.blood` (`App.step_flow`).
//!
//! Pure state structs: the UI owns one per cell/layer and calls
//! `advance(dt)` each frame; the return value says whether
//! anything is still moving, so the frame loop can stop. All
//! rates are per second and `dt` is clamped, so a stalled frame
//! cannot make the physics jump.

use std::f64::consts::PI;

use super::material::{air_gap, clamp_range};
use super::treemap::Rect;

/// Longest frame step the animation integrates; longer stalls
/// are treated as this much time.
pub const MAX_DT: f64 = 0.05;

/// Clamp a frame step to `0.0..=MAX_DT`; NaN counts as no time.
pub fn clamp_dt(dt: f64) -> f64 {
    if dt.is_nan() {
        0.0
    } else {
        dt.clamp(0.0, MAX_DT)
    }
}

/// Exponential ease factor for a rate per second over `dt`:
/// `1 - exp(-dt * rate)`, the shape every glide here uses.
pub fn ease_factor(dt: f64, rate: f64) -> f64 {
    1.0 - (-clamp_dt(dt) * rate).exp()
}

/// Smoothstep easing of a `0.0..=1.0` progress.
pub fn smoothstep(progress: f64) -> f64 {
    let t = progress.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// One cell's glide toward its place in its frame, in fractions
/// of the frame (upstream `Cell.now` / `Cell.rest`), plus its
/// fade-in. Everything in a frame travels along with it because
/// positions are frame-relative.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileMotion {
    /// Where the cell is, in fractions of its frame.
    pub now: Rect,
    /// Where the cell belongs, in fractions of its frame.
    pub rest: Rect,
    /// Fade-in, `0.0..=1.0`.
    pub seen: f64,
}

impl TileMotion {
    /// A settled, fully faded-in tile at `rest`.
    pub fn settled(rest: Rect) -> Self {
        Self {
            now: rest,
            rest,
            seen: 1.0,
        }
    }

    /// A tile appearing at `rest`, fading in from nothing.
    pub fn appearing(rest: Rect) -> Self {
        Self {
            now: rest,
            rest,
            seen: 0.0,
        }
    }

    /// How far the cell is from its place, as a fraction of the
    /// frame (upstream `Cell.off`).
    pub fn off(&self) -> f64 {
        (self.rest.x - self.now.x)
            .abs()
            .max((self.rest.y - self.now.y).abs())
            .max((self.rest.w - self.now.w).abs())
            .max((self.rest.h - self.now.h).abs())
    }

    /// Move by `dt` seconds. While a scan is `reading` the glide
    /// is slower (rate 7) than once settled (rate 11), so tiles
    /// do not chase every batch. Snaps to rest once within
    /// 0.0006 of the frame. Returns whether still moving.
    pub fn advance(&mut self, dt: f64, reading: bool) -> bool {
        let dt = clamp_dt(dt);
        let mut moving = false;
        if self.seen < 1.0 {
            self.seen = (self.seen + dt * 3.0).min(1.0);
            moving = true;
        }
        if self.off() > 0.0006 {
            let ease = ease_factor(dt, if reading { 7.0 } else { 11.0 });
            self.now = Rect::new(
                self.now.x + (self.rest.x - self.now.x) * ease,
                self.now.y + (self.rest.y - self.now.y) * ease,
                self.now.w + (self.rest.w - self.now.w) * ease,
                self.now.h + (self.rest.h - self.now.h) * ease,
            );
            moving = true;
        } else {
            self.now = self.rest;
        }
        moving
    }
}

/// Gravity for the wave rates, points per second squared. Low,
/// so a vessel looks larger than it is (upstream `GRAVITY`).
pub const GRAVITY: f64 = 700.0;

/// One vessel's liquid: the level spring, the three standing
/// waves and how stirred the surface is (upstream `Cell` liquid
/// fields). Width/height are the tile size in points, kept here
/// because the wave rates depend on the vessel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiquidMotion {
    /// How full the vessel is now, around `0.0..=1.0` (the
    /// spring may overshoot a little).
    pub level: f64,
    /// How full it will be.
    pub goal: f64,
    /// Level velocity, per second.
    pub speed: f64,
    /// Height of the three slowest waves that fit the vessel.
    pub wave: [f64; 3],
    /// Wave velocities.
    pub push: [f64; 3],
    /// How rough the surface is, `0.0..=1.0`.
    pub stir: f64,
    /// Horizontal position of the last impulse, as a fraction.
    pub contact: f64,
    /// Fading pointer reflection on a dry tile.
    pub light: f64,
    pub width: f64,
    pub height: f64,
}

impl LiquidMotion {
    pub fn new(width: f64, height: f64, goal: f64) -> Self {
        Self {
            level: 0.0,
            goal: goal.clamp(0.0, 1.0),
            speed: 0.0,
            wave: [0.0; 3],
            push: [0.0; 3],
            stir: 0.0,
            contact: 0.5,
            light: 0.0,
            width,
            height,
        }
    }

    /// Liquid depth the waves see, at least a point.
    fn depth_now(&self) -> f64 {
        (self.height * self.level.clamp(0.0, 1.0) - air_gap(self.height)).max(1.0)
    }

    /// Half-waves per point of wave `n`, times pi.
    fn k(&self, n: usize) -> f64 {
        (n + 1) as f64 * PI / self.width.max(1.0)
    }

    /// Squared rate of wave `n`, radians per second:
    /// `rate^2 = g * k * tanh(k * depth)`, so a small vessel
    /// ripples and a large one heaves without per-size tuning.
    fn rate2(&self, n: usize, depth: f64) -> f64 {
        let e = (-2.0 * (self.k(n) * depth).min(8.0)).exp();
        GRAVITY * self.k(n) * (1.0 - e) / (1.0 + e)
    }

    /// Push the liquid at `x` points from the left edge, with
    /// `force` points per second (upstream `Cell.splash`). A dry
    /// or short vessel does not splash.
    pub fn splash(&mut self, x: f64, force: f64) {
        if self.level <= 0.0 || self.height < 30.0 || self.width <= 0.0 {
            return;
        }
        self.contact = (x / self.width).clamp(0.0, 1.0);
        let depth = self.depth_now();
        for n in 0..3 {
            // A wave with speed v and rate r gets v / r points
            // high; higher than this it would break.
            let most =
                self.rate2(n, depth).sqrt() * (self.height * 0.09).min(22.0) / (n + 1) as f64;
            let push = self.push[n] + force * (self.k(n) * x).cos() / (n + 1) as f64;
            self.push[n] = clamp_range(push, -most, most);
        }
        self.stir = (self.stir + force.abs() * 0.012).min(1.0);
    }

    /// Move the liquid on by `dt` seconds. False once it is
    /// still: level settled, waves below their cutoffs, stir
    /// decayed and the dry-tile light faded.
    pub fn advance(&mut self, dt: f64) -> bool {
        let dt = clamp_dt(dt);
        let mut moving = false;
        // A spring that overshoots a little, so the level
        // arrives like a liquid.
        let pull = (self.goal - self.level) * 46.0 - self.speed * 8.0;
        self.speed += pull * dt;
        self.level += self.speed * dt;
        if (self.goal - self.level).abs() < 0.0008 && self.speed.abs() < 0.003 {
            self.level = self.goal;
            self.speed = 0.0;
        } else {
            moving = true;
        }
        if self.level <= 0.0 && !moving {
            self.light = (self.light - dt * 2.4).max(0.0);
            return self.light > 0.0;
        }
        self.light = 0.0;
        let depth = self.depth_now();
        for n in 0..3 {
            let rate2 = self.rate2(n, depth);
            // Two half steps keep a fast ripple in a narrow
            // vessel stable at a low frame rate.
            for _ in 0..2 {
                self.push[n] +=
                    (-rate2 * self.wave[n] - (0.7 + 0.5 * n as f64) * self.push[n]) * dt * 0.5;
                self.wave[n] += self.push[n] * dt * 0.5;
            }
            if self.wave[n].abs() > 0.04 || self.push[n].abs() > 0.4 {
                moving = true;
            } else {
                self.wave[n] = 0.0;
                self.push[n] = 0.0;
            }
        }
        self.stir *= (-dt * 1.45).exp();
        if self.stir < 0.015 {
            self.stir = 0.0;
        } else {
            moving = true;
        }
        moving
    }
}

/// The shown total easing toward the found total (upstream
/// `App.shown` / `App.found`): exponential at rate 6, snapping
/// once within five megabytes so the number can rest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TotalMotion {
    pub shown: f64,
    pub goal: f64,
}

impl TotalMotion {
    pub fn new(goal: f64) -> Self {
        Self { shown: 0.0, goal }
    }

    pub fn advance(&mut self, dt: f64) -> bool {
        if (self.goal - self.shown).abs() > 5.0e6 {
            self.shown += (self.goal - self.shown) * ease_factor(dt, 6.0);
            true
        } else {
            self.shown = self.goal;
            false
        }
    }
}

/// Seconds the 3D cutaway takes to spread or fold.
pub const SPREAD_SECONDS: f64 = 0.82;

/// The 3D spread: `0.0` flat, `1.0` fully spread, moving
/// linearly in time and eased when read (upstream `Flow.spread`
/// / `Flow.ease`), with the flow clock and replay flag
/// (upstream `Flow.clock` / `Flow.replay` / `Flow.paused`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SpreadMotion {
    pub spread: f64,
    pub open: bool,
    /// Seconds on the flow clock; advances unless `paused`,
    /// resets when a replay reopens. Painters read it (mod 8)
    /// for stream/drop phases.
    pub clock: f64,
    pub paused: bool,
    /// Fold shut, then reopen from a zero clock (upstream
    /// replay): set while closed or closing.
    pub replay: bool,
}

impl SpreadMotion {
    /// Eased spread for the projection: smoothstep of `spread`.
    pub fn ease(&self) -> f64 {
        smoothstep(self.spread)
    }

    /// Move by `dt` seconds (upstream `App.step_flow`).
    /// Returns whether the frame loop must keep going, which
    /// is not quite "spread changed":
    /// - closed, flat and not replaying: `false`, clock held;
    /// - opening: the clock runs unless paused (pausing does
    ///   not stop the spread itself), and the return is
    ///   `!paused || spread < 1.0` — an open, unpaused flow
    ///   keeps the loop alive for the stream animation;
    /// - closing: always `true` for that frame, including the
    ///   frame that reaches 0; reaching 0 either reopens for
    ///   replay with the clock reset, or settles closed (the
    ///   caller drops its layers/files then, upstream).
    pub fn advance(&mut self, dt: f64) -> bool {
        if !self.open && self.spread <= 0.0 && !self.replay {
            return false;
        }
        let dt = clamp_dt(dt);
        if !self.paused {
            self.clock += dt;
        }
        let delta = dt / SPREAD_SECONDS;
        if self.open {
            self.spread = (self.spread + delta).min(1.0);
            !self.paused || self.spread < 1.0
        } else {
            self.spread = (self.spread - delta).max(0.0);
            if self.spread == 0.0 {
                if self.replay {
                    self.replay = false;
                    self.open = true;
                    self.clock = 0.0;
                }
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: f64 = 1.0 / 60.0;

    #[test]
    fn dt_is_clamped() {
        assert_eq!(clamp_dt(1.0), MAX_DT);
        assert_eq!(clamp_dt(-1.0), 0.0);
        assert_eq!(clamp_dt(f64::NAN), 0.0);
        assert_eq!(clamp_dt(FRAME), FRAME);
    }

    #[test]
    fn glide_converges_and_snaps() {
        let rest = Rect::new(0.5, 0.25, 0.5, 0.75);
        let mut tile = TileMotion {
            now: Rect::new(0.0, 0.0, 0.1, 0.1),
            rest,
            seen: 1.0,
        };
        let mut frames = 0;
        while tile.advance(FRAME, false) {
            frames += 1;
            assert!(frames < 600, "glide never settled");
        }
        assert_eq!(tile.now, rest);
        assert_eq!(tile.off(), 0.0);
        // Reading glides slower than settled.
        let mut reading = TileMotion {
            now: Rect::new(0.0, 0.0, 0.1, 0.1),
            rest,
            seen: 1.0,
        };
        let mut settled = reading;
        reading.advance(FRAME, true);
        settled.advance(FRAME, false);
        assert!(reading.off() > settled.off());
        // Within the snap threshold it rests immediately.
        let mut near = TileMotion::settled(rest);
        near.now.x += 0.0005;
        assert!(!near.advance(FRAME, false));
        assert_eq!(near.now, rest);
    }

    #[test]
    fn fade_in_takes_a_third_of_a_second() {
        let mut tile = TileMotion::appearing(Rect::new(0.0, 0.0, 1.0, 1.0));
        assert!(tile.advance(FRAME, false));
        assert!((tile.seen - FRAME * 3.0).abs() < 1e-12);
        for _ in 0..30 {
            tile.advance(FRAME, false);
        }
        assert_eq!(tile.seen, 1.0);
        assert!(!tile.advance(FRAME, false));
    }

    #[test]
    fn level_spring_overshoots_bounded_then_settles() {
        let mut liquid = LiquidMotion::new(300.0, 200.0, 1.0);
        let mut peak = 0.0_f64;
        let mut frames = 0;
        while liquid.advance(FRAME) {
            peak = peak.max(liquid.level);
            frames += 1;
            assert!(frames < 1200, "spring never settled");
        }
        // Overshoots like a liquid, but bounded.
        assert!(peak > 1.0, "peak {peak}");
        assert!(peak < 1.25, "peak {peak}");
        assert_eq!(liquid.level, 1.0);
        assert_eq!(liquid.speed, 0.0);
    }

    #[test]
    fn splash_stirs_and_decays_to_still() {
        let mut liquid = LiquidMotion::new(300.0, 200.0, 0.8);
        liquid.level = 0.8;
        liquid.splash(40.0, 46.0);
        assert!(liquid.stir > 0.0);
        assert!(liquid.push.iter().any(|push| *push != 0.0));
        let mut frames = 0;
        while liquid.advance(FRAME) {
            frames += 1;
            assert!(frames < 3600, "waves never settled");
            assert!(liquid.wave.iter().all(|wave| wave.abs() < 30.0));
        }
        assert_eq!(liquid.stir, 0.0);
        assert_eq!(liquid.wave, [0.0; 3]);
        // A dry vessel does not splash.
        let mut dry = LiquidMotion::new(300.0, 200.0, 0.0);
        dry.splash(40.0, 46.0);
        assert_eq!(dry.stir, 0.0);
        assert!(!dry.advance(FRAME));
    }

    #[test]
    fn stir_decays_exponentially() {
        let mut liquid = LiquidMotion::new(300.0, 200.0, 0.5);
        liquid.level = 0.5;
        liquid.stir = 1.0;
        liquid.advance(0.05);
        let expect = (-0.05_f64 * 1.45).exp();
        assert!((liquid.stir - expect).abs() < 1e-12);
        liquid.stir = 0.016;
        liquid.advance(0.05);
        assert_eq!(liquid.stir, 0.0);
    }

    #[test]
    fn total_eases_and_snaps() {
        let mut total = TotalMotion::new(1.0e9);
        assert!(total.advance(FRAME));
        assert!(total.shown > 0.0 && total.shown < 1.0e9);
        let mut frames = 0;
        while total.advance(FRAME) {
            frames += 1;
            assert!(frames < 1200, "total never settled");
        }
        assert_eq!(total.shown, 1.0e9);
        // Small goals snap at once.
        let mut small = TotalMotion::new(1.0e6);
        assert!(!small.advance(FRAME));
        assert_eq!(small.shown, 1.0e6);
    }

    #[test]
    fn spread_takes_its_time_and_eases() {
        let mut spread = SpreadMotion {
            spread: 0.0,
            open: true,
            ..SpreadMotion::default()
        };
        // Half the time: half spread, ease is the midpoint.
        for _ in 0..41 {
            spread.advance(0.01);
        }
        assert!((spread.spread - 0.5).abs() < 0.02, "{}", spread.spread);
        assert!((spread.ease() - 0.5).abs() < 0.03);
        // Open and unpaused keeps the loop alive (the stream
        // animates); pausing lets it rest once spread is 1.
        let mut frames = 0;
        while spread.spread < 1.0 {
            assert!(spread.advance(FRAME));
            frames += 1;
            assert!(frames < 120, "spread never finished");
        }
        assert!(spread.advance(FRAME), "open flow stays alive");
        assert!(spread.clock > 0.0);
        spread.paused = true;
        assert!(!spread.advance(FRAME), "paused at full spread rests");
        let held = spread.clock;
        spread.advance(FRAME);
        assert_eq!(spread.clock, held, "paused clock holds");
        spread.paused = false;
        assert_eq!(spread.spread, 1.0);
        assert_eq!(spread.ease(), 1.0);
        // Folding back down takes the same time.
        spread.open = false;
        assert!(spread.advance(FRAME));
        while spread.spread > 0.0 {
            // Closing reports true even on the frame it lands.
            assert!(spread.advance(FRAME));
        }
        assert_eq!(spread.spread, 0.0);
        assert_eq!(spread.ease(), 0.0);
        // Settled closed: no work, clock held.
        let held = spread.clock;
        assert!(!spread.advance(FRAME));
        assert_eq!(spread.clock, held);
        // Replay: fold to zero reopens with a reset clock.
        spread.spread = 0.01;
        spread.replay = true;
        assert!(spread.advance(0.05));
        assert!(spread.open && !spread.replay);
        assert_eq!(spread.clock, 0.0);
        assert_eq!(spread.spread, 0.0);
    }
}
