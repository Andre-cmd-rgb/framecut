//! Random titles in every script, with styles and margins from sensible to absurd, at frames
//! from one pixel to phone and cinema shapes: nothing panics, text stays inside the safe area,
//! and the pixels are premultiplied and the same in both formats.
//!
//! `FRAMECUT_FUZZ=<n>` tries n times as many; `FRAMECUT_FUZZ_SEED=<seed>` only that one.

use fc_core::{Rational, Time};
use fc_titles::{
    Align, Backing, Color, FadeCurve, MAX_FRAME_SIDE, MAX_TEXT_CHARS, PixelFormat, Pixels, Rect,
    SafeArea, Shadow, Template, TitleImage, TitleLayout, TitleLine, TitleSpec, layout, render,
    render_layout,
};
use serde_json::json;

/// xorshift64*: deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 20) % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn one_of<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize].clone()
    }

    /// 0 to 1.
    fn part(&mut self) -> f32 {
        self.below(1001) as f32 / 1000.0
    }

    /// Usually up to `usual`, sometimes anything a file or a formula can hold.
    fn number(&mut self, usual: f32) -> f32 {
        if self.chance(85) {
            return self.part() * usual;
        }
        let odd = [
            0.0,
            -0.0,
            -usual,
            1.0,
            -1.0,
            1e-30,
            1e6,
            f32::MAX,
            f32::MIN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
        ];
        self.one_of(&odd)
    }

    fn time(&mut self) -> Time {
        let n = self.below(4000) as i64 - 200;
        Time::from_seconds(Rational::new(n, self.one_of(&[1, 24, 1000, 48000, 90001])))
    }
}

/// Words and signs a title may hold, and ones that upset layout: marks without a letter,
/// ligatures, letters that grow as capitals, joiners, direction and line controls.
#[rustfmt::skip]
const PIECES: [&str; 48] = [
    "Morocco", "Amina Haddad", "fjord", "office", "Straße", "ŉ", "ǆ", "ΐ", "İstanbul", "12:30",
    "1/2", "—", "…", "(", ")", "https://example.com/a?b=c", "Supercalifragilisticexpialidocious",
    "الصويرة", "موكادور", "١٢٣", "لا", "שלום", "ⵜⴰⵎⴰⵣⵉⵖⵜ", "東京タワー", "서울", "กรุงเทพ", "नमस्ते",
    "👨‍👩‍👧‍👦", "🇲🇦", "👍🏽", "\u{301}", "\u{323}\u{301}\u{302}", "a\u{334}\u{335}\u{336}", "\u{ad}", "\u{200B}",
    "\u{200D}", "\u{200F}", "\u{202E}", "\u{2067}", "\u{2069}", "\u{A0}", "\u{FEFF}", "\u{FFFD}",
    "\u{0}\u{7}\u{1B}", "\t", "\u{E000}", "\u{10FFFF}", "\u{1D11E}",
];

fn text(rng: &mut Rng) -> String {
    let words = match rng.below(400) {
        // Far more than is laid out: slow, so mostly for longer runs.
        0 => rng.below(3000),
        1..=9 => 0,
        10..=49 => rng.below(60),
        _ => 1 + rng.below(6),
    };
    let one = rng.chance(10).then(|| rng.one_of(&PIECES));
    let mut out = String::new();
    for _ in 0..words {
        out.push_str(one.unwrap_or_else(|| rng.one_of(&PIECES)));
        out.push_str(rng.one_of(&[" ", " ", " ", "", "", "\n", "\r\n", "\u{2028}", "  "]));
        if rng.chance(2) {
            // Any character at all.
            out.extend(char::from_u32(rng.below(0x11_0000) as u32));
        }
    }
    out
}

fn color(rng: &mut Rng) -> Color {
    let [r, g, b, ..] = rng.next().to_be_bytes();
    let any = Color::rgb(r, g, b);
    rng.one_of(&[Color::WHITE, Color::BLACK, Color::rgb(255, 0, 0), any])
}

fn title(rng: &mut Rng) -> TitleSpec {
    let template = rng.one_of(&[
        Template::CenteredTitle,
        Template::LowerThird,
        Template::PlaceAndDate,
        Template::Unknown("end_credits".into()),
    ]);
    let lines = (0..rng.below(4)).map(|_| {
        let mut line = TitleLine::new(text(rng));
        if rng.chance(30) {
            line.weight = Some(rng.one_of(&[0, 100, 333, 400, 900, u16::MAX]));
        }
        if rng.chance(30) {
            line.size = Some(rng.number(0.2));
        }
        line.color = rng.chance(20).then(|| color(rng));
        if rng.chance(20) {
            line.tracking = Some(rng.number(0.3));
        }
        line.uppercase = rng.chance(30).then(|| rng.chance(50));
        line
    });
    let lines: Vec<TitleLine> = lines.collect();
    let mut spec = TitleSpec::new(template, [""; 0]);
    spec.lines = lines;
    spec.color = color(rng);
    spec.align = rng.one_of(&[
        None,
        None,
        Some(Align::Left),
        Some(Align::Center),
        Some(Align::Right),
    ]);
    if rng.chance(40) {
        spec.safe_area = SafeArea {
            left: rng.number(0.45),
            top: rng.number(0.45),
            right: rng.number(0.45),
            bottom: rng.number(0.45),
        };
    }
    if rng.chance(30) {
        spec.backing = rng.chance(70).then(|| Backing {
            color: color(rng),
            opacity: rng.number(1.0),
            padding_x: rng.number(0.1),
            padding_y: rng.number(0.1),
            corner_radius: rng.number(0.05),
            ..Backing::default()
        });
    }
    if rng.chance(30) {
        spec.shadow = rng.chance(70).then(|| Shadow {
            color: color(rng),
            opacity: rng.number(1.0),
            offset_x: rng.number(0.05),
            offset_y: rng.number(0.05),
            blur: rng.number(0.02),
            ..Shadow::default()
        });
    }
    (spec.fade_in, spec.fade_out) = (rng.time(), rng.time());
    spec.fade_curve = rng.one_of(&[FadeCurve::Linear, FadeCurve::Smooth]);
    if rng.chance(20) {
        spec.extra
            .insert("motion".into(), json!({ "kind": "slide" }));
    }
    spec
}

fn frame(rng: &mut Rng) -> (u32, u32) {
    let side = |rng: &mut Rng| 1 + rng.below(400) as u32;
    match rng.below(20) {
        0 => (side(rng), side(rng)),
        1 => (1 + rng.below(3) as u32, side(rng)),
        2 => (side(rng), 1 + rng.below(3) as u32),
        3 => rng.one_of(&[
            (0, 0),
            (0, 90),
            (160, 0),
            (MAX_FRAME_SIDE + 1, 9),
            (9, u32::MAX),
        ]),
        4 => (1280, 720),
        n => rng.one_of(
            &[(320, 180), (180, 320), (256, 108), (240, 180)]
                .map(|(w, h)| if n < 10 { (w + 1, h - 1) } else { (w, h) }),
        ),
    }
}

fn finite(r: &Rect) -> bool {
    [r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite())
}

/// Every number is finite, no more text is laid out than allowed, and the text and its box
/// lie in the safe area.
fn check_layout(spec: &TitleSpec, l: &TitleLayout) {
    assert!(finite(&l.safe) && l.scale > 0.0 && l.scale <= 1.0, "{l:?}");
    // Capitals of a letter are at most three.
    let chars: usize = l.lines.iter().map(|l| l.text.chars().count()).sum();
    assert!(chars <= 3 * MAX_TEXT_CHARS, "{chars}");
    for line in &l.lines {
        assert!(line.source < spec.lines.len());
        let mut numbers = vec![line.x, line.baseline, line.width, line.size, line.weight];
        numbers.extend(line.glyphs.iter().flat_map(|g| [g.x, g.dy]));
        assert!(numbers.iter().all(|v| v.is_finite()), "{line:?}");
        assert!(line.size > 0.0, "{line:?}");
    }
    if l.lines.is_empty() {
        return;
    }
    assert!(finite(&l.text), "{:?}", l.text);
    // Sliver frames and thousands of blank lines can't hold readable text at any size.
    if (0.2..=5.0).contains(&l.aspect) && l.scale > 0.002 {
        assert!(
            l.safe.contains(&l.ink, 1e-4),
            "{:?} outside {:?}",
            l.ink,
            l.safe
        );
        if let Some(b) = l.backing {
            assert!(l.safe.contains(&b, 1e-4), "box {b:?} outside {:?}", l.safe);
        }
    }
}

/// The image lies in the frame, no color is above its alpha, and only a shadow leaves the
/// safe area.
fn check_image(spec: &TitleSpec, l: &TitleLayout, image: &TitleImage) {
    let samples: Vec<u32> = match &image.pixels {
        Pixels::Rgba8(p) => p.iter().map(|&v| v.into()).collect(),
        Pixels::Rgba16(p) => p.iter().map(|&v| v.into()).collect(),
    };
    assert_eq!(
        samples.len(),
        image.width as usize * image.height as usize * 4
    );
    assert_eq!(
        image.byte_len(),
        samples.len() * image.format().bytes_per_pixel() / 4
    );
    assert!(image.x + image.width <= image.frame_width || image.is_empty());
    assert!(image.y + image.height <= image.frame_height || image.is_empty());
    let premultiplied = |p: &[u32]| p[0].max(p[1]).max(p[2]) <= p[3];
    assert!(
        samples.chunks(4).all(premultiplied),
        "a color above its alpha"
    );

    let shape = (0.2..=5.0).contains(&l.aspect) && l.scale > 0.002;
    if let Some([x0, y0, x1, y1]) = image.visible_bounds()
        && spec.shadow.is_none()
        && shape
    {
        let safe = l.safe.to_pixels(image.frame_height);
        let seen = Rect::new(x0 as f32, y0 as f32, x1 as f32, y1 as f32);
        // Edge pixels are covered in part, and baselines snap to whole pixels.
        assert!(safe.contains(&seen, 1.5), "{seen:?} outside {safe:?}");
    }
}

fn check(seed: u64) {
    let mut rng = Rng::new(seed);
    let spec = title(&mut rng);
    let (width, height) = frame(&mut rng);
    let l = layout(&spec, width, height);
    check_layout(&spec, &l);

    let rgba8 = render(&spec, width, height, PixelFormat::Rgba8);
    let rgba16 = render_layout(&spec, &l, width, height, PixelFormat::Rgba16);
    for image in [&rgba8, &rgba16] {
        assert_eq!((image.frame_width, image.frame_height), (width, height));
        check_image(&spec, &l, image);
    }
    if width.max(height) > MAX_FRAME_SIDE || width.min(height) == 0 {
        assert!(rgba8.is_empty());
    }
    let place = |i: &TitleImage| (i.x, i.y, i.width, i.height);
    assert_eq!(place(&rgba8), place(&rgba16));
    if let (Pixels::Rgba8(low), Pixels::Rgba16(high)) = (&rgba8.pixels, &rgba16.pixels) {
        let same = |(&l, &h): (&u8, &u16)| (i32::from(l) * 257 - i32::from(h)).abs() <= 129;
        assert!(low.iter().zip(high).all(same), "the formats differ");
    }

    let duration = rng.time();
    for _ in 0..8 {
        let t = rng.time();
        let opacity = spec.opacity_at(t, duration);
        assert!((0.0..=1.0).contains(&opacity), "{opacity} at {t:?}");
        if t < Time::ZERO || t >= duration {
            assert_eq!(opacity, 0.0);
        } else if t >= spec.fade_in && duration - t >= spec.fade_out {
            assert_eq!(opacity, 1.0);
        }
    }

    // What is saved reads back the same. Numbers JSON doesn't have are saved as `null`; a file
    // may hold ones as good as infinite instead.
    let json = spec.to_json();
    let read = TitleSpec::from_json(&json.replace("null", "-1e300")).unwrap();
    if !json.contains("null") {
        assert_eq!(read, spec);
    }
    let again = TitleSpec::from_value(read.to_value()).unwrap();
    assert_eq!(again, read);
    check_layout(&read, &layout(&read, width, height));
}

#[test]
fn random_titles_lay_out_and_render() {
    let number = |name: &str| {
        let value = std::env::var(name).ok()?;
        Some(
            value
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("{name}={value}")),
        )
    };
    let seeds = match number("FRAMECUT_FUZZ_SEED") {
        Some(seed) => seed..seed + 1,
        None => 0..100 * number("FRAMECUT_FUZZ").unwrap_or(1),
    };
    for seed in seeds {
        let checked = std::panic::catch_unwind(|| check(seed));
        if checked.is_err() {
            let spec = title(&mut Rng::new(seed));
            panic!("seed {seed} fails: {spec:?}");
        }
    }
}
