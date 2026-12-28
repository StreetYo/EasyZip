//! Рисунок значков: программа — стеклянная папка с молнией, файл архива — лист в таком же
//! кармане. Рисуется при сборке (build.rs) отдельно для каждого размера: в мелких зубцы и
//! бегунок молнии ложатся ровно на точки экрана, поэтому не расплываются.
//!
//! Координаты — от 0 до 64 при любом размере.

type Color = [f32; 4];
/// Лево, верх, право, низ.
type Box4 = [f32; 4];

/// Цвета стекла: от голубого через основной синий программы к фиолетовому.
const SKY: u32 = 0x7CD0FF;
const BLUE: u32 = 0x2A78F0;
const VIOLET: u32 = 0x6A55EE;
const WHITE: u32 = 0xFFFFFF;

fn hex(c: u32, a: f32) -> Color {
    [(c >> 16 & 255) as f32 / 255.0, (c >> 8 & 255) as f32 / 255.0, (c & 255) as f32 / 255.0, a]
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// Расстояние до прямоугольника со скруглёнными углами (внутри — отрицательное).
fn round_box(x: f32, y: f32, [l, t, r, b]: Box4, q: f32) -> f32 {
    let dx = (x - (l + r) / 2.0).abs() - (r - l) / 2.0 + q;
    let dy = (y - (t + b) / 2.0).abs() - (b - t) / 2.0 + q;
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - q
}

/// Расстояние до выпуклого многоугольника (вершины по часовой стрелке).
fn polygon(x: f32, y: f32, v: &[[f32; 2]]) -> f32 {
    let (mut dist, mut inside) = (f32::MAX, true);
    for (i, a) in v.iter().enumerate() {
        let b = v[(i + 1) % v.len()];
        let (ex, ey) = (b[0] - a[0], b[1] - a[1]);
        let (wx, wy) = (x - a[0], y - a[1]);
        let k = ((wx * ex + wy * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
        dist = dist.min((wx - ex * k).hypot(wy - ey * k));
        inside &= ex * wy - ey * wx >= 0.0;
    }
    if inside { -dist } else { dist }
}

/// Рисунок size×size; цвет хранится умноженным на непрозрачность.
struct Canvas {
    size: usize,
    px: Vec<Color>,
}

impl Canvas {
    /// Точек экрана в единице рисунка.
    fn scale(&self) -> f32 {
        self.size as f32 / 64.0
    }

    /// Мелкий размер: вместо подробностей — целые точки.
    fn small(&self) -> bool {
        self.size <= 24
    }

    /// Ближайшая граница точек экрана.
    fn snap(&self, v: f32) -> f32 {
        (v * self.scale()).round() / self.scale()
    }

    fn fill(&mut self, dist: impl Fn(f32, f32) -> f32, color: impl Fn(f32, f32) -> Color) {
        self.soft(0.0, dist, color);
    }

    /// `blur` — ширина размытого края (для теней); 0 — обычный сглаженный край.
    fn soft(&mut self, blur: f32, dist: impl Fn(f32, f32) -> f32, color: impl Fn(f32, f32) -> Color) {
        let s = self.scale();
        let width = (blur * s).max(1.0);
        for i in 0..self.px.len() {
            let (x, y) = (((i % self.size) as f32 + 0.5) / s, ((i / self.size) as f32 + 0.5) / s);
            let mut k = (0.5 - dist(x, y) * s / width).clamp(0.0, 1.0);
            if k == 0.0 {
                continue;
            }
            if blur > 0.0 {
                k *= k * (3.0 - 2.0 * k);
            }
            let c = color(x, y);
            let a = c[3] * k;
            let p = &mut self.px[i];
            for j in 0..3 {
                p[j] = c[j] * a + p[j] * (1.0 - a);
            }
            p[3] = a + p[3] * (1.0 - a);
        }
    }

    /// Кромка стекла: светлая линия по краю, к низу гаснет.
    fn rim(&mut self, dist: impl Fn(f32, f32) -> f32, top: f32, bottom: f32, bright: f32) {
        if self.size < 30 {
            return;
        }
        let w = (1.0 / self.scale()).max(0.75);
        let shape = |x: f32, y: f32| {
            let d = dist(x, y);
            d.max(-(d + w))
        };
        self.fill(shape, |_, y| hex(WHITE, bright * (1.0 - (y - top) / (bottom - top)).max(0.0).powf(1.5) + 0.07));
    }

    /// Молния посередине рисунка: от `top` вниз зубцы, под ними бегунок.
    fn zipper(&mut self, top: f32, k: f32) {
        let s = self.scale();
        let p = 1.0 / s;
        let (small, tiny, cx) = (self.small(), self.size <= 20, 32.0);
        let px = |v: f32, min: f32| (v * k * s).round().max(min) * p;
        let top = self.snap(top);
        let step = px(3.4, 2.0);
        let tooth = if step * s < 2.5 { p } else { px(2.1, 1.0) };
        let half = if small { p } else { px(3.6, 2.0) };
        let over = if small {
            half
        } else if self.size < 48 {
            0.0
        } else {
            half * 0.22
        };
        let count = if small { 2.0 } else { (14.0 * k / step).round() };
        let gap = if small { 0.0 } else { step - tooth };
        let round = if self.size < 64 { 0.0 } else { tooth * 0.38 };
        let teeth = |x: f32, y: f32| {
            let i = ((y - top) / step).floor();
            if i < 0.0 || i >= count {
                return f32::MAX;
            }
            let y0 = top + i * step + gap;
            let (l, r) = if i as i32 % 2 == 0 { (cx - half, cx + over) } else { (cx - over, cx + half) };
            round_box(x, y, [l, y0, r, y0 + tooth], round)
        };
        self.fill(teeth, |_, _| hex(WHITE, 0.97));

        let y = self.snap(top + count * step + gap * 0.6);
        let (w, h) = if tiny { (p, 2.0 * p) } else { (px(4.4, 2.0), px(10.0, 4.0)) };
        let round = if tiny { 0.0 } else { (2.2 * k).min(w * 0.5) };
        let (hole_w, hole_y) = (px(1.7, 1.0), self.snap(y + h * 0.5));
        let hole = [cx - hole_w, hole_y, cx + hole_w, hole_y + px(2.8, 1.0)];
        let hole_round = if s >= 1.0 { 0.9 * k } else { 0.0 };
        let slider = |x: f32, py: f32| {
            let body = round_box(x, py, [cx - w, y, cx + w, y + h], round);
            if tiny { body } else { body.max(-round_box(x, py, hole, hole_round)) }
        };
        self.fill(slider, |_, _| hex(WHITE, 1.0));
    }

    fn into_rgba(self) -> Vec<u8> {
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let straight = |p: Color| {
            let a = p[3].max(1e-6);
            [byte(p[0] / a), byte(p[1] / a), byte(p[2] / a), byte(p[3])]
        };
        self.px.into_iter().flat_map(straight).collect()
    }
}

/// Цвет стекла в точке прямоугольника: наискосок сверху слева вниз направо.
fn glass(x: f32, y: f32, [l, t, r, b]: Box4) -> Color {
    let k = ((x - l) / (r - l) * 0.55 + (y - t) / (b - t) * 0.75) / 1.3;
    let mid = 0.45;
    if k < mid { mix(hex(SKY, 1.0), hex(BLUE, 1.0), k / mid) } else { mix(hex(BLUE, 1.0), hex(VIOLET, 1.0), (k - mid) / (1.0 - mid)) }
}

/// Значок программы: папка с молнией.
fn folder(c: &mut Canvas) {
    let (outer, k): (Box4, f32) = if c.small() { ([0.6, 8.0, 63.4, 57.5], 0.8) } else { ([3.0, 8.0, 61.0, 57.0], 1.0) };
    let [l, t, r, b] = outer.map(|v| c.snap(v));
    let (q, h, s) = (6.5, b - t, c.scale());
    // Верх задней стенки (без язычка) и верх передней.
    let (back_top, front_top) = (c.snap(t + h * 0.125), c.snap(t + h * 0.27));

    let tab = c.snap(l + (r - l) * 0.40);
    let slope =
        [[l + q, t + q], [tab - q * 0.45, t + q], [tab - q * 0.25 + back_top - t, back_top + q * 1.2], [l + q, back_top + q * 2.0]];
    let small = c.small();
    let back = |x: f32, y: f32| {
        let ear = if small { round_box(x, y, [l, t, tab, b], q * 0.75) } else { polygon(x, y, &slope) - q };
        ear.min(round_box(x, y, [l, back_top, r, b], q))
    };
    c.fill(back, |x, y| {
        let top = mix(hex(0x3C97F7, 1.0), hex(0x2370E4, 1.0), (x - l) / (r - l));
        mix(top, hex(0x1746B2, 1.0), (y - t) / (h * 0.36))
    });
    c.rim(back, t, t + h * 0.3, 0.35);
    // Тень передней стенки — только на задней.
    c.soft(
        4.0,
        |x, y| round_box(x, y, [l, front_top - 1.0, r, b], q),
        |x, y| hex(0x061A55, 0.42 * (0.5 - back(x, y) * s).clamp(0.0, 1.0)),
    );

    let front = [l, front_top, r, b];
    c.fill(|x, y| round_box(x, y, front, q), |x, y| glass(x, y, front));
    c.rim(|x, y| round_box(x, y, front, q), front_top, b, 0.62);
    c.zipper(front_top, k);
}

/// Значок архивов, открываемых в EasyZip: лист с загнутым углом, снизу — стекло с молнией.
fn document(c: &mut Canvas) {
    let small = c.small();
    let (outer, q, fold, k): (Box4, _, _, _) =
        if small { ([8.0, 0.6, 56.0, 63.4], 4.0, 13.0, 0.8) } else { ([10.0, 3.0, 54.0, 61.0], 5.5, 14.0, 0.95) };
    let area @ [l, t, r, b] = outer.map(|v| c.snap(v));
    let (fold, s) = (c.snap(fold), c.scale());
    let line = (1.0 / s).max(0.9);

    let cut = |x: f32, y: f32| ((x - (r - fold)) - (y - t)) * std::f32::consts::FRAC_1_SQRT_2;
    let page = |x: f32, y: f32| round_box(x, y, area, q).max(cut(x, y));
    c.fill(page, |_, y| mix(hex(WHITE, 1.0), hex(0xE3EDFD, 1.0), (y - t) / (b - t) * 1.6));
    let border = |x: f32, y: f32| {
        let d = page(x, y);
        d.max(-(d + line))
    };
    c.fill(border, |_, _| hex(0x8FA9D6, 1.0));
    c.fill(
        |x, y| round_box(x, y, [r - fold, t - 20.0, r + 20.0, t + fold], q * 0.6).max(cut(x, y)),
        |x, y| mix(hex(0xD5E6FF, 1.0), hex(0x8FBCFA, 1.0), ((x - (r - fold)) + (t + fold - y)) / fold * 0.6),
    );

    let top = c.snap(27.0);
    c.soft(4.0, |_, y| top - 1.0 - y, |x, y| hex(0x0A2A70, 0.28 * (0.5 - page(x, y) * s).clamp(0.0, 1.0)));
    let pocket = |x: f32, y: f32| round_box(x, y, [l, top - 20.0, r, b], q).max(top - y);
    c.fill(pocket, |x, y| glass(x, y, [l, top, r, b]));
    c.rim(pocket, top, b, 0.6);
    c.zipper(top, k);
}

#[derive(Clone, Copy)]
pub enum Kind {
    App,
    Archive,
}

/// Рисунок size×size, по четыре байта на точку: красный, зелёный, синий, непрозрачность.
pub fn rgba(kind: Kind, size: usize) -> Vec<u8> {
    let mut c = Canvas { size, px: vec![[0.0; 4]; size * size] };
    match kind {
        Kind::App => folder(&mut c),
        Kind::Archive => document(&mut c),
    }
    c.into_rgba()
}

/// Файл .ico с 32-битными точечными рисунками: обычные размеры и те, что Windows берёт при
/// масштабе 125–250 % (чтобы не растягивать соседние).
pub fn ico(kind: Kind) -> Vec<u8> {
    let sizes = [16u32, 20, 24, 30, 32, 36, 40, 48, 60, 64, 72, 80, 96, 128, 256];
    let images: Vec<Vec<u8>> = sizes.iter().map(|&s| bitmap(&rgba(kind, s as usize), s)).collect();
    let mut f = vec![0, 0, 1, 0];
    f.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&s, img) in sizes.iter().zip(&images) {
        let dim = if s >= 256 { 0 } else { s as u8 };
        f.extend_from_slice(&[dim, dim, 0, 0]);
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&32u16.to_le_bytes());
        f.extend_from_slice(&(img.len() as u32).to_le_bytes());
        f.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    f.extend(images.into_iter().flatten());
    f
}

/// Один рисунок внутри .ico: заголовок, строки снизу вверх и пустая маска.
fn bitmap(rgba: &[u8], s: u32) -> Vec<u8> {
    let mask = (s.div_ceil(32) * 4 * s) as usize;
    let mut d = Vec::with_capacity(40 + rgba.len() + mask);
    for v in [40u32, s, s * 2] {
        d.extend_from_slice(&v.to_le_bytes());
    }
    d.extend_from_slice(&1u16.to_le_bytes());
    d.extend_from_slice(&32u16.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&(rgba.len() as u32 + mask as u32).to_le_bytes());
    d.extend_from_slice(&[0u8; 16]);
    for row in rgba.chunks_exact(s as usize * 4).rev() {
        for p in row.chunks_exact(4) {
            d.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    d.resize(d.len() + mask, 0);
    d
}
