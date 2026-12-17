//! The desktop's own fonts (the ones GTK apps use), followed live, so the text
//! changes together with the theme. The app's built-in choice stays behind
//! them, for characters and icons they don't have.

use eframe::egui::{Context, FontData, FontDefinitions, FontFamily, FontTweak, epaint::text::VariationCoords};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime};

/// The interface font and the fixed-width one, as the desktop names them.
#[derive(Clone, PartialEq, Default, Debug)]
pub struct Names {
    ui: Option<String>,
    mono: Option<String>,
}

#[derive(Clone, PartialEq, Debug)]
struct Face {
    file: String,
    index: u32,
    weight: f32,
    style: String,
}

/// Sets the fonts, and sets them again whenever the desktop's change. A second
/// call (a new window, other settings) takes over from the first.
pub fn install(ctx: &Context, base: FontDefinitions) {
    static ROUND: AtomicU64 = AtomicU64::new(0);
    let round = ROUND.fetch_add(1, Relaxed) + 1;
    let mut seen = stamps();
    let mut now = names();
    ctx.set_fonts(with(&base, &now));
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if ROUND.load(Relaxed) != round {
                return;
            }
            let s = stamps();
            if s == seen {
                continue;
            }
            seen = s;
            let n = names();
            if n.ui.is_some() && n != now {
                ctx.set_fonts(with(&base, &n));
                ctx.request_repaint();
                now = n;
            }
        }
    });
}

/// `base` with the desktop's fonts in front.
pub fn with(base: &FontDefinitions, names: &Names) -> FontDefinitions {
    let mut f = base.clone();
    let (ui, ui_weight) = names.ui.as_deref().map(faces).unwrap_or_default();
    let (mono, mono_weight) = names.mono.as_deref().map(faces).unwrap_or_default();
    let named = |n: &str| FontFamily::Name(n.into());
    for (family, key, faces, weight) in [
        (FontFamily::Proportional, "system", &ui, ui_weight),
        (named("medium"), "system-medium", &ui, ui_weight.max(100.0)),
        (named("bold"), "system-bold", &ui, ui_weight.max(200.0)),
        (FontFamily::Monospace, "system-mono", &mono, mono_weight),
        (named("term"), "system-mono", &mono, mono_weight),
    ] {
        let Some(chain) = f.families.get_mut(&family) else { continue };
        let Some(data) = nearest(faces, weight).and_then(|face| read(face, &f.font_data)) else { continue };
        // A font picked for the terminal in the settings stays first.
        let at = chain.iter().take_while(|n| *n == "term").count();
        chain.insert(at, key.into());
        f.font_data.insert(key.into(), Arc::new(data));
    }
    f
}

pub fn names() -> Names {
    Names { ui: setting("font-name").or_else(gtk_font), mono: setting("monospace-font-name") }
}

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn setting(key: &str) -> Option<String> {
    let v = run("gsettings", &["get", "org.gnome.desktop.interface", key])?;
    let v = v.trim().trim_matches(['\'', '"']).trim();
    (!v.is_empty()).then(|| v.to_string())
}

fn config() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
}

fn gtk_font() -> Option<String> {
    let text = std::fs::read_to_string(config().join("gtk-3.0/settings.ini")).ok()?;
    let v = text.lines().find_map(|l| l.trim().strip_prefix("gtk-font-name")?.trim_start().strip_prefix('='))?.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// When the files behind those settings last changed. Desktops can keep their
/// own dconf database next to the usual one, so all of them count.
fn stamps() -> [Option<SystemTime>; 2] {
    let changed = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let dconf = std::fs::read_dir(config().join("dconf")).ok().and_then(|d| d.flatten().filter_map(|e| changed(e.path())).max());
    [dconf, changed(config().join("gtk-3.0/settings.ini"))]
}

/// "Inter Semi-Bold 10" without the size.
fn words(name: &str) -> Vec<&str> {
    let mut w: Vec<&str> = name.split_whitespace().collect();
    if w.len() > 1 && w.last().is_some_and(|l| l.trim_end_matches("px").parse::<f32>().is_ok()) {
        w.pop();
    }
    w
}

/// The installed upright faces of a font, and the weight its name asks for.
/// The last words of a name can be the style ("Monocraft Nerd Font Book").
fn faces(name: &str) -> (Vec<Face>, f32) {
    let words = words(name);
    for cut in (1..=words.len()).rev() {
        let mut family = words[..cut].join(" ");
        if ["sans", "sans-serif", "serif", "monospace", "system-ui"].contains(&family.to_lowercase().as_str()) {
            family = run("fc-match", &["-f", "%{family[0]}", &family]).unwrap_or(family);
        }
        let pattern = family.trim_end_matches(',').chars().flat_map(|c| if "\\-:,".contains(c) { vec!['\\', c] } else { vec![c] }).collect::<String>();
        let list = run("fc-list", &["-f", "%{file}\t%{index}\t%{weight}\t%{slant}\t%{width}\t%{style[0]}\n", &pattern]).unwrap_or_default();
        let faces = parse(&list);
        if !faces.is_empty() {
            let plain = |s: &str| s.to_lowercase().replace([' ', '-'], "");
            let style = plain(&words[cut..].concat());
            let weight = faces.iter().find(|f| !style.is_empty() && plain(&f.style) == style).map_or(80.0, |f| f.weight);
            return (faces, weight);
        }
    }
    Default::default()
}

/// Upright, normal-width faces in files egui can read.
fn parse(list: &str) -> Vec<Face> {
    list.lines()
        .filter_map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            let [file, index, weight, slant, width, style] = c[..] else { return None };
            let ext = file.rsplit('.').next().unwrap_or_default().to_lowercase();
            let fits = ["ttf", "otf", "ttc", "otc"].contains(&ext.as_str()) && slant == "0" && (width.is_empty() || width == "100");
            // A variable font is listed once as a whole too, with a range for its weight.
            Some(Face { file: file.into(), index: index.parse().ok()?, weight: weight.parse().ok()?, style: style.into() }).filter(|_| fits)
        })
        .collect()
}

fn nearest(faces: &[Face], weight: f32) -> Option<&Face> {
    faces.iter().min_by(|a, b| (a.weight - weight).abs().total_cmp(&(b.weight - weight).abs()).then_with(|| (a.index, &a.file).cmp(&(b.index, &b.file))))
}

fn read(face: &Face, loaded: &std::collections::BTreeMap<String, Arc<FontData>>) -> Option<FontData> {
    let bytes = std::fs::read(&face.file).ok()?;
    if ![&[0, 1, 0, 0][..], b"OTTO", b"true", b"ttcf"].contains(&bytes.get(..4)?) {
        return None;
    }
    // Several weights can be in one (big) file: kept in memory once.
    let mut data = match loaded.values().find(|d| d.bytes() == &bytes[..]) {
        Some(d) => FontData::from_blob(d.font.clone(), 0),
        None => FontData::from_owned(bytes),
    };
    // The upper half numbers a variable font's named weights; egui takes the weight itself.
    data.index = face.index & 0xffff;
    Some(data.tweak(FontTweak { coords: VariationCoords::new([(b"wght", css_weight(face.weight))]), ..Default::default() }))
}

/// Fontconfig's weights on the usual 100 to 900 scale.
fn css_weight(w: f32) -> f32 {
    let scale = [(0.0, 100.0), (40.0, 200.0), (50.0, 300.0), (80.0, 400.0), (100.0, 500.0), (180.0, 600.0), (200.0, 700.0), (205.0, 800.0), (210.0, 900.0)];
    scale.iter().min_by(|a, b| (a.0 - w).abs().total_cmp(&(b.0 - w).abs())).map_or(400.0, |s| s.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_right_face() {
        assert_eq!(words("Monocraft Nerd Font Book 10"), ["Monocraft", "Nerd", "Font", "Book"]);
        assert_eq!(words("Inter 10.5"), ["Inter"]);
        let f = parse(
            "/f/A.ttc\t0\t80\t0\t100\tRegular\n/f/A.ttc\t3\t80\t100\t100\tItalic\n/f/A-Bold.woff2\t0\t200\t0\t100\tBold\n\
             /f/A.ttc\t4\t200\t0\t100\tBold\n/f/V.ttf\t0\t[0 210]\t0\t[62.5 100]\tRegular\n/f/V.ttf\t327680\t100\t0\t100\tMedium\n",
        );
        assert_eq!(f.len(), 3);
        assert_eq!(nearest(&f, 80.0).unwrap().index, 0);
        assert_eq!(nearest(&f, 200.0).unwrap().index, 4);
        assert_eq!(nearest(&f, 100.0).unwrap().index, 327680);
        assert_eq!((css_weight(75.0), css_weight(180.0)), (400.0, 600.0));
        assert!(nearest(&[], 80.0).is_none());
    }

    #[test]
    fn missing_fonts_leave_the_built_in_ones() {
        let base = FontDefinitions::default();
        let gone = Names { ui: Some("No Such Font Anywhere 10".into()), mono: None };
        assert_eq!(with(&base, &gone).families, base.families);
    }
}
