//! Значки программы из SVG: `cargo run -p icons` пересобирает `assets/*.ico`.
//!
//! Мелкие размеры (до 24 пикселей) рисуются по упрощённым SVG: в 16 пикселях
//! прожилки и завитки усиков сливаются в кашу.

use std::path::{Path, PathBuf};

use resvg::{tiny_skia, usvg};

/// Значок, набор размеров и какие SVG для них брать.
struct Icon {
    out: &'static str,
    sizes: &'static [u32],
    small_svg: &'static str,
    svg: &'static str,
}

const SMALL_UP_TO: u32 = 24;

const ICONS: [Icon; 2] = [
    // Файл программы, окно, панель задач: белая бабочка на прозрачном фоне.
    Icon {
        out: "repeatmyscreen.ico",
        sizes: &[16, 20, 24, 32, 40, 48, 64, 256],
        small_svg: "butterfly-small.svg",
        svg: "butterfly.svg",
    },
    // Трей: белая бабочка на прозрачном фоне.
    Icon {
        out: "tray.ico",
        sizes: &[16, 20, 24, 32, 40, 48, 64],
        small_svg: "butterfly-small.svg",
        svg: "butterfly.svg",
    },
];

fn render(path: &Path, size: u32) -> Result<Vec<u8>, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let tree = usvg::Tree::from_data(&data, &usvg::Options::default())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size).ok_or("пустой размер")?;
    let scale = size as f32 / tree.size().width().max(tree.size().height());
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // tiny-skia хранит цвет, умноженный на прозрачность; в .ico – обычный.
    Ok(pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect())
}

fn main() -> Result<(), String> {
    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets");
    for icon in &ICONS {
        let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
        for &size in icon.sizes {
            let svg = if size <= SMALL_UP_TO {
                icon.small_svg
            } else {
                icon.svg
            };
            let rgba = render(&assets.join(svg), size)?;
            let image = ico::IconImage::from_rgba_data(size, size, rgba);
            dir.add_entry(ico::IconDirEntry::encode(&image).map_err(|e| e.to_string())?);
        }
        let out = assets.join(icon.out);
        let file = std::fs::File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        dir.write(file).map_err(|e| e.to_string())?;
        println!("{}: {:?}", out.display(), icon.sizes);
    }
    Ok(())
}
