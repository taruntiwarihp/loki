//! The orb, drawn in software: a rotating plexus sphere (nodes + edges)
//! with a glowing core, in light-emission style on a transparent frame.
//! Output is premultiplied BGRA, ready for a layered window.

use std::f32::consts::TAU;

#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub spin: f32,
    pub scale: f32,
    pub glow: f32,
    pub flick: f32,
    pub tint: [f32; 3],
}

const JADE: [f32; 3] = [0.12, 0.68, 0.48];
const EMERALD: [f32; 3] = [0.24, 1.0, 0.66];
const CORE: [f32; 3] = [0.85, 1.0, 0.42];
const VIOLET: [f32; 3] = [0.48, 0.29, 0.84];
const LILAC: [f32; 3] = [0.79, 0.65, 1.0];
const RED: [f32; 3] = [1.0, 0.36, 0.36];

pub fn look(state: &str) -> Look {
    let l = |spin, scale, glow, flick, tint| Look { spin, scale, glow, flick, tint };
    match state {
        "listening" => l(0.32, 1.04, 0.95, 0.0, EMERALD),
        "thinking" => l(0.55, 0.97, 0.85, 0.35, VIOLET),
        "acting" => l(0.42, 1.0, 0.95, 0.15, CORE),
        "speaking" => l(0.22, 1.05, 0.95, 0.0, EMERALD),
        "confirm" => l(0.08, 1.0, 0.9, 0.0, LILAC),
        "error" => l(0.05, 0.94, 0.75, 0.5, RED),
        _ => l(0.10, 0.92, 0.55, 0.0, JADE),
    }
}

pub fn label(state: &str) -> &'static str {
    match state {
        "listening" => "LOKI · LISTENING",
        "thinking" => "LOKI · THINKING",
        "acting" => "LOKI · ACTING",
        "speaking" => "LOKI · SPEAKING",
        "confirm" => "LOKI · AWAITING YES",
        "error" => "LOKI · ERROR",
        _ => "LOKI",
    }
}

/// Small deterministic RNG (no dependencies, same orb every run).
struct Rng(u32);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 % 10_000) as f32 / 10_000.0
    }
}

pub struct Orb {
    nodes: Vec<[f32; 3]>,
    sizes: Vec<f32>,
    edges: Vec<(usize, usize)>,
    angle: f32,
    t: f32,
    cur: Look,
    rng: Rng,
}

impl Default for Orb {
    fn default() -> Self {
        Self::new(110)
    }
}

impl Orb {
    pub fn new(n: usize) -> Self {
        let mut rng = Rng(0x9E37_79B9);
        let mut nodes = Vec::with_capacity(n);
        let golden = std::f32::consts::PI * (3.0 - 5f32.sqrt());
        for i in 0..n {
            // Fibonacci sphere, with some points pulled inside for depth.
            let y = 1.0 - (i as f32 / (n - 1) as f32) * 2.0;
            let r = (1.0 - y * y).sqrt();
            let th = golden * i as f32;
            let depth = if rng.next() < 0.22 { 0.35 + rng.next() * 0.5 } else { 0.9 + rng.next() * 0.1 };
            nodes.push([th.cos() * r * depth, y * depth, th.sin() * r * depth]);
        }
        let sizes = (0..n).map(|_| 0.7 + rng.next() * 0.9).collect();
        let mut edges = Vec::new();
        for i in 0..n {
            let mut near: Vec<(f32, usize)> = (0..n)
                .filter(|&j| j != i)
                .map(|j| {
                    let d = (0..3).map(|k| (nodes[i][k] - nodes[j][k]).powi(2)).sum::<f32>();
                    (d, j)
                })
                .collect();
            near.sort_by(|a, b| a.0.total_cmp(&b.0));
            for &(d, j) in near.iter().take(4) {
                if d < 0.42 && !edges.contains(&(j, i)) {
                    edges.push((i, j));
                }
            }
        }
        Self { nodes, sizes, edges, angle: 0.0, t: 0.0, cur: look("idle"), rng }
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Draw one frame. `buf` is premultiplied RGBA in f32, `w`×`h`;
    /// the orb is centred at (cx, cy) with radius `r`. `level` 0..1 = voice.
    pub fn draw(&mut self, buf: &mut [[f32; 4]], w: usize, h: usize, cx: f32, cy: f32, r: f32, state: &str, level: f32, dt: f32) {
        let target = look(state);
        let k = (dt * 4.0).min(1.0);
        let lerp = |a: f32, b: f32| a + (b - a) * k;
        self.cur = Look {
            spin: lerp(self.cur.spin, target.spin),
            scale: lerp(self.cur.scale, target.scale),
            glow: lerp(self.cur.glow, target.glow),
            flick: lerp(self.cur.flick, target.flick),
            tint: [lerp(self.cur.tint[0], target.tint[0]), lerp(self.cur.tint[1], target.tint[1]), lerp(self.cur.tint[2], target.tint[2])],
        };
        self.t += dt;
        self.angle = (self.angle + self.cur.spin * dt * TAU * 0.25) % TAU;
        let c = self.cur;
        let breathe = 1.0 + 0.025 * (self.t * 1.6).sin() + level * 0.10;
        let rad = r * c.scale * breathe;

        // Project.
        let (sa, ca) = self.angle.sin_cos();
        let (st, ct) = (0.38f32).sin_cos();
        let proj: Vec<(f32, f32, f32)> = self
            .nodes
            .iter()
            .map(|p| {
                let x = p[0] * ca + p[2] * sa;
                let z = -p[0] * sa + p[2] * ca;
                let y = p[1] * ct - z * st;
                let z = p[1] * st + z * ct;
                let persp = 1.0 / (1.6 - z * 0.45);
                (cx + x * rad * persp * 1.15, cy + y * rad * persp * 1.15, (z + 1.0) * 0.5)
            })
            .collect();

        // Soft halo and core.
        glow(buf, w, h, cx, cy, rad * 1.25, c.tint, 0.10 * c.glow);
        glow(buf, w, h, cx, cy, rad * 0.42, mix(c.tint, CORE, 0.6), 0.55 * c.glow * (1.0 + level * 0.6));
        glow(buf, w, h, cx, cy, rad * 0.14, [1.0, 1.0, 0.9], 0.6 * c.glow);

        // Edges.
        for &(a, b) in &self.edges {
            let (pa, pb) = (proj[a], proj[b]);
            let depth = (pa.2 + pb.2) * 0.5;
            let alpha = (0.10 + depth * 0.32) * c.glow;
            line(buf, w, h, pa.0, pa.1, pb.0, pb.1, c.tint, alpha);
        }
        // Nodes.
        for (i, p) in proj.iter().enumerate() {
            let mut a = (0.35 + p.2 * 0.65) * c.glow;
            if c.flick > 0.01 && self.rng.next() < c.flick * 0.25 {
                a *= 0.25;
            }
            let col = mix(c.tint, [0.95, 1.0, 1.0], 0.45 * p.2);
            dot(buf, w, h, p.0, p.1, (1.0 + p.2 * 1.3) * self.sizes[i] * (r / 55.0), col, a);
        }
    }
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

#[inline]
fn add(buf: &mut [[f32; 4]], w: usize, h: usize, x: i32, y: i32, c: [f32; 3], a: f32) {
    if x < 0 || y < 0 || x as usize >= w || y as usize >= h || a <= 0.0 {
        return;
    }
    let p = &mut buf[y as usize * w + x as usize];
    // Additive light: colour adds, coverage grows toward 1.
    p[0] += c[0] * a;
    p[1] += c[1] * a;
    p[2] += c[2] * a;
    p[3] += a * (1.0 - p[3]).max(0.0);
}

fn glow(buf: &mut [[f32; 4]], w: usize, h: usize, cx: f32, cy: f32, r: f32, c: [f32; 3], a: f32) {
    let (x0, x1) = ((cx - r).floor().max(0.0) as i32, (cx + r).ceil().min(w as f32 - 1.0) as i32);
    let (y0, y1) = ((cy - r).floor().max(0.0) as i32, (cy + r).ceil().min(h as f32 - 1.0) as i32);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = (((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt() / r).min(1.0);
            let f = (1.0 - d).powi(2);
            add(buf, w, h, x, y, c, a * f);
        }
    }
}

fn dot(buf: &mut [[f32; 4]], w: usize, h: usize, cx: f32, cy: f32, r: f32, c: [f32; 3], a: f32) {
    let rr = r * 2.2;
    for y in (cy - rr).floor() as i32..=(cy + rr).ceil() as i32 {
        for x in (cx - rr).floor() as i32..=(cx + rr).ceil() as i32 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let core = (1.0 - (d - r * 0.6).max(0.0) / (r * 0.6 + 0.6)).clamp(0.0, 1.0);
            let halo = (1.0 - d / rr).clamp(0.0, 1.0).powi(2) * 0.35;
            add(buf, w, h, x, y, c, a * (core + halo));
        }
    }
}

fn line(buf: &mut [[f32; 4]], w: usize, h: usize, x0: f32, y0: f32, x1: f32, y1: f32, c: [f32; 3], a: f32) {
    let len = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
    let n = (len * 1.5).ceil().max(1.0) as usize;
    let step = a / 1.5;
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let (x, y) = (x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
        // Bilinear splat: smooth, sub-pixel lines.
        let (fx, fy) = (x.floor(), y.floor());
        let (dx, dy) = (x - fx, y - fy);
        let (ix, iy) = (fx as i32, fy as i32);
        add(buf, w, h, ix, iy, c, step * (1.0 - dx) * (1.0 - dy));
        add(buf, w, h, ix + 1, iy, c, step * dx * (1.0 - dy));
        add(buf, w, h, ix, iy + 1, c, step * (1.0 - dx) * dy);
        add(buf, w, h, ix + 1, iy + 1, c, step * dx * dy);
    }
}

/// f32 premultiplied RGBA → u32 premultiplied BGRA (what Windows wants).
pub fn to_bgra(src: &[[f32; 4]], dst: &mut [u32]) {
    for (s, d) in src.iter().zip(dst.iter_mut()) {
        let a = s[3].clamp(0.0, 1.0);
        // Colour can't exceed alpha in premultiplied form; bright light
        // raises alpha instead (keeps it glowing, not grey).
        let m = s[0].max(s[1]).max(s[2]);
        let a = a.max(m.min(1.0));
        let r = s[0].min(a);
        let g = s[1].min(a);
        let b = s[2].min(a);
        *d = ((a * 255.0) as u32) << 24 | ((r * 255.0) as u32) << 16 | ((g * 255.0) as u32) << 8 | (b * 255.0) as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orb_draws_inside_and_leaves_corners_clear() {
        let (w, h) = (140, 140);
        let mut orb = Orb::default();
        assert!(orb.edge_count() > 100, "a real plexus, got {}", orb.edge_count());
        let mut f = vec![[0.0; 4]; w * h];
        orb.draw(&mut f, w, h, 70.0, 70.0, 55.0, "speaking", 0.5, 0.033);
        let mut px = vec![0u32; w * h];
        to_bgra(&f, &mut px);
        let alpha = |x: usize, y: usize| px[y * w + x] >> 24;
        assert!(alpha(70, 70) > 200, "bright core");
        assert_eq!(alpha(0, 0), 0, "transparent corner");
        for p in &px {
            let a = p >> 24;
            assert!((p >> 16 & 0xff) <= a && (p >> 8 & 0xff) <= a && (p & 0xff) <= a, "valid premultiplied pixel");
        }
    }
}
