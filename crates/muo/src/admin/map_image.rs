//! A map's overview image, drawn from the client files: one pixel per 2×2 tiles, coloured from `radarcol.mul` by the
//! top static, or else the land tile. Runs on its own thread; it reads the files itself, never the world.

use std::io::{self, Write};
use std::path::Path;

use muo_data::tile_matrix::TileMatrix;

use super::game::MapSource;

/// Tiles per pixel, on each axis. The page scales dot positions by the same number.
pub const SCALE: i32 = 2;

pub fn render(src: &MapSource, out: &Path) -> io::Result<()> {
    let err = |e: muo_data::DataError| io::Error::other(e.to_string());
    let radar_path = src
        .dirs
        .find("radarcol.mul")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "radarcol.mul not found"))?;
    let radar: Vec<u16> = std::fs::read(radar_path)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let color = |index: usize| radar.get(index).copied().unwrap_or(0);

    // shortcut: the matrix caches every block it reads (a few hundred MB for Felucca at peak); read block by block
    // and drop each if that is ever too much for the host.
    let mut tiles = TileMatrix::open(
        &src.dirs,
        src.file_index,
        src.map_id,
        src.width,
        src.height,
        &src.options,
    )
    .map_err(err)?;
    let (w, h) = (src.width / SCALE, src.height / SCALE);
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for py in 0..h {
        for px in 0..w {
            let (x, y) = (px * SCALE, py * SCALE);
            let top = tiles.get_static_block(x >> 3, y >> 3)[(x & 7) as usize][(y & 7) as usize]
                .iter()
                .max_by_key(|t| t.z)
                .map(|t| 0x4000 + usize::from(t.id));
            let c = match top {
                Some(i) => color(i),
                None => color((tiles.get_land_tile(x, y).id as u16 & 0x3FFF) as usize),
            };
            // ARGB1555 to 8-bit RGB
            for shift in [10, 5, 0] {
                rgb.push((((c >> shift) & 0x1F) as u32 * 255 / 31) as u8);
            }
        }
    }
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Written aside and renamed, so a half-written image is never served.
    let tmp = out.with_extension("tmp");
    std::fs::write(&tmp, png(w as u32, h as u32, &rgb)?)?;
    std::fs::rename(tmp, out)
}

/// An 8-bit RGB PNG.
pub fn png(width: u32, height: u32, rgb: &[u8]) -> io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(rgb.len() + height as usize);
    for row in rgb.chunks(width as usize * 3) {
        raw.push(0); // filter: none
        raw.extend_from_slice(row);
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&raw)?;
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8 bits, RGB, deflate, no filter, no interlace
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z.finish()?);
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(ty);
    out.extend_from_slice(data);
    let mut crc = flate2::Crc::new();
    crc.update(ty);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

#[cfg(test)]
mod tests {
    #[test]
    fn png_layout() {
        let p = super::png(2, 1, &[255, 0, 0, 0, 0, 255]).unwrap();
        assert_eq!(&p[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&p[12..16], b"IHDR");
        // every PNG ends with the same IEND chunk, whose CRC is fixed
        assert_eq!(&p[p.len() - 12..], b"\0\0\0\0IEND\xae\x42\x60\x82");
    }

    /// Draws Felucca from the client in `MUO_CLIENT_DIR` into `MUO_MAP_OUT` (default: the temp folder).
    #[test]
    #[ignore = "needs the UO client files"]
    fn felucca_from_client() {
        let dir = std::env::var("MUO_CLIENT_DIR").expect("MUO_CLIENT_DIR");
        let out = std::env::var("MUO_MAP_OUT")
            .map_or_else(|_| std::env::temp_dir().join("felucca.png"), Into::into);
        let src = super::MapSource {
            dirs: muo_data::DataDirectories::new([dir]),
            options: Default::default(),
            file_index: 0,
            map_id: 0,
            width: 7168,
            height: 4096,
        };
        super::render(&src, &out).unwrap();
        assert!(std::fs::metadata(&out).unwrap().len() > 100_000);
    }
}
