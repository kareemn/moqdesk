//! Scaling the remote framebuffer into the window and compositing the cursor.

use crate::decode::Image;

#[derive(Clone)]
pub struct CursorShape {
	pub width: usize,
	pub height: usize,
	pub hot_x: i32,
	pub hot_y: i32,
	pub rgba: Vec<u8>,
}

/// Maps between window pixels and remote framebuffer pixels (aspect-preserving fit).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
	pub scale: f64,
	pub remote: (usize, usize),
	draw_origin: (usize, usize),
	draw_size: (usize, usize),
}

impl Viewport {
	pub fn fit(window: (usize, usize), remote: (usize, usize)) -> Self {
		let scale = (window.0 as f64 / remote.0 as f64).min(window.1 as f64 / remote.1 as f64);
		let offset_x = (window.0 as f64 - remote.0 as f64 * scale) / 2.0;
		let offset_y = (window.1 as f64 - remote.1 as f64 * scale) / 2.0;
		let x0 = offset_x.round().max(0.0) as usize;
		let y0 = offset_y.round().max(0.0) as usize;
		let dw = ((remote.0 as f64 * scale).round() as usize).min(window.0 - x0);
		let dh = ((remote.1 as f64 * scale).round() as usize).min(window.1 - y0);
		Self {
			scale,
			remote,
			draw_origin: (x0, y0),
			draw_size: (dw, dh),
		}
	}

	pub fn remote_point(self, x: f64, y: f64) -> (u16, u16) {
		let (x0, y0) = self.draw_origin;
		let (dw, dh) = self.draw_size;
		let rx = sample_axis(x - x0 as f64, dw, self.scale, self.remote.0);
		let ry = sample_axis(y - y0 as f64, dh, self.scale, self.remote.1);
		(rx as u16, ry as u16)
	}

	pub fn press_point(self, x: f64, y: f64) -> Option<(u16, u16)> {
		let (x0, y0) = self.draw_origin;
		let (dw, dh) = self.draw_size;
		((x0 as f64..(x0 + dw) as f64).contains(&x) && (y0 as f64..(y0 + dh) as f64).contains(&y))
			.then(|| self.remote_point(x, y))
	}
}

fn sample_axis(offset: f64, draw_len: usize, scale: f64, remote_len: usize) -> usize {
	if offset < 0.0 {
		0
	} else if offset >= draw_len as f64 {
		remote_len - 1
	} else {
		sample_pixel(offset as usize, scale, remote_len)
	}
}

fn sample_pixel(offset: usize, scale: f64, remote_len: usize) -> usize {
	((offset as f64 / scale) as usize).min(remote_len - 1)
}

/// Nearest-neighbour scale `image` into `out` (window-sized, 0RGB), letterboxed in black.
pub fn blit(image: &Image, out: &mut [u32], window: (usize, usize)) -> Viewport {
	let (ww, _) = window;
	let vp = Viewport::fit(window, (image.width, image.height));
	out.fill(0);
	let (x0, y0) = vp.draw_origin;
	let (dw, dh) = vp.draw_size;
	if (dw, dh) == (image.width, image.height) {
		for y in 0..dh {
			let src = &image.pixels[y * image.width..][..dw];
			out[(y0 + y) * ww + x0..][..dw].copy_from_slice(src);
		}
		return vp;
	}
	let xs: Vec<usize> = (0..dw).map(|x| sample_pixel(x, vp.scale, image.width)).collect();
	for y in 0..dh {
		let sy = sample_pixel(y, vp.scale, image.height);
		let src = &image.pixels[sy * image.width..][..image.width];
		let dst = &mut out[(y0 + y) * ww + x0..][..dw];
		for (d, &sx) in dst.iter_mut().zip(&xs) {
			*d = src[sx];
		}
	}
	vp
}

/// Alpha-blend `cursor` into a remote-sized 0RGB image with its hotspot at `(x, y)`.
pub fn composite(image: &mut Image, cursor: &CursorShape, x: i32, y: i32) {
	let (left, top) = (x - cursor.hot_x, y - cursor.hot_y);
	for cy in 0..cursor.height {
		let iy = top + cy as i32;
		if iy < 0 || iy >= image.height as i32 {
			continue;
		}
		for cx in 0..cursor.width {
			let ix = left + cx as i32;
			if ix < 0 || ix >= image.width as i32 {
				continue;
			}
			let p = &cursor.rgba[(cy * cursor.width + cx) * 4..][..4];
			let a = p[3] as u32;
			if a == 0 {
				continue;
			}
			let dst = &mut image.pixels[iy as usize * image.width + ix as usize];
			let [_, dr, dg, db] = dst.to_be_bytes();
			let mix = |s: u8, d: u8| ((s as u32 * a + d as u32 * (255 - a)) / 255) as u8;
			*dst = u32::from_be_bytes([0, mix(p[0], dr), mix(p[1], dg), mix(p[2], db)]);
		}
	}
}

pub fn save_png(image: &Image, path: &std::path::Path) -> anyhow::Result<()> {
	let file = std::io::BufWriter::new(std::fs::File::create(path)?);
	let mut encoder = png::Encoder::new(file, image.width as u32, image.height as u32);
	encoder.set_color(png::ColorType::Rgb);
	encoder.set_depth(png::BitDepth::Eight);
	let data: Vec<u8> = image
		.pixels
		.iter()
		.flat_map(|p| p.to_be_bytes()[1..].to_vec())
		.collect();
	encoder.write_header()?.write_image_data(&data)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn viewport_letterbox() {
		let vp = Viewport::fit((200, 100), (100, 100));
		assert_eq!((vp.scale, vp.draw_origin), (1.0, (50, 0)));
		assert_eq!(vp.remote_point(50.0, 0.0), (0, 0));
		assert_eq!(vp.remote_point(149.0, 99.0), (99, 99));
		assert_eq!(vp.remote_point(0.0, 500.0), (0, 99));
	}

	#[test]
	fn press_point_matches_rendered_image() {
		let horizontal = Viewport::fit((201, 100), (100, 100));
		assert_eq!(horizontal.press_point(50.0, 40.0), None);
		assert_eq!(horizontal.press_point(51.0, 40.0), Some((0, 40)));
		assert_eq!(horizontal.press_point(150.0, 40.0), Some((99, 40)));
		assert_eq!(horizontal.press_point(151.0, 40.0), None);

		let vertical = Viewport::fit((100, 201), (100, 100));
		assert_eq!(vertical.press_point(40.0, 50.0), None);
		assert_eq!(vertical.press_point(40.0, 51.0), Some((40, 0)));
		assert_eq!(vertical.press_point(40.0, 150.0), Some((40, 99)));
		assert_eq!(vertical.press_point(40.0, 151.0), None);
	}

	#[test]
	fn press_point_samples_the_drawn_pixels_at_fractional_offsets() {
		for (window, remote, first, last) in [
			((6, 2), (6, 4), (2, 0), (4, 1)),
			((2, 6), (4, 6), (0, 2), (1, 4)),
			((16, 2), (5, 3), (6, 0), (8, 1)),
			((2, 16), (3, 5), (0, 6), (1, 8)),
		] {
			let image = Image {
				width: remote.0,
				height: remote.1,
				pixels: (1..=(remote.0 * remote.1) as u32).collect(),
			};
			let mut out = vec![0; window.0 * window.1];
			let vp = blit(&image, &mut out, window);
			for (x, y) in [first, last] {
				let (rx, ry) = vp.press_point(x as f64, y as f64).unwrap();
				let drawn = out[y * window.0 + x];
				assert_eq!(image.pixels[ry as usize * image.width + rx as usize], drawn);
			}
			for y in first.1..=last.1 {
				for x in first.0..=last.0 {
					let (x, y) = (x as f64, y as f64);
					assert_eq!(vp.press_point(x, y), Some(vp.remote_point(x, y)));
				}
			}
			assert_eq!(
				vp.remote_point(window.0 as f64, window.1 as f64),
				((remote.0 - 1) as u16, (remote.1 - 1) as u16)
			);
		}
	}

	#[test]
	fn viewport_margin_reaches_remote_edge_when_downscaled() {
		let horizontal = Viewport::fit((120, 100), (1000, 1000));
		assert_eq!(horizontal.remote_point(9.0, 50.0), (0, 500));
		assert_eq!(horizontal.remote_point(109.0, 50.0), (990, 500));
		assert_eq!(horizontal.press_point(109.0, 50.0), Some((990, 500)));
		assert_eq!(horizontal.remote_point(110.0, 50.0), (999, 500));
		assert_eq!(horizontal.press_point(110.0, 50.0), None);

		let vertical = Viewport::fit((100, 120), (1000, 1000));
		assert_eq!(vertical.remote_point(50.0, 9.0), (500, 0));
		assert_eq!(vertical.remote_point(50.0, 109.0), (500, 990));
		assert_eq!(vertical.press_point(50.0, 109.0), Some((500, 990)));
		assert_eq!(vertical.remote_point(50.0, 110.0), (500, 999));
		assert_eq!(vertical.press_point(50.0, 110.0), None);
	}

	#[test]
	fn blit_scales() {
		let image = Image {
			width: 2,
			height: 2,
			pixels: vec![1, 2, 3, 4],
		};
		let mut out = vec![9; 16];
		blit(&image, &mut out, (4, 4));
		assert_eq!(out, vec![1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]);
	}

	#[test]
	fn composite_blends_at_hotspot() {
		let mut image = Image {
			width: 3,
			height: 1,
			pixels: vec![0; 3],
		};
		let cursor = CursorShape {
			width: 1,
			height: 1,
			hot_x: 0,
			hot_y: 0,
			rgba: vec![255, 0, 0, 255],
		};
		composite(&mut image, &cursor, 1, 0);
		assert_eq!(image.pixels, vec![0, 0x00ff0000, 0]);
	}
}
