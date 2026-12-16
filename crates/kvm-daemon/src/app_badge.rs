//! Taskbar icon of a streamed app: the Yest KVM logo with the app's icon in the corner.

use kvm_stream::ViewerIcon;

const LOGO: &[u8] = include_bytes!("../../kvm-ui/assets/yest-app-icon-48.png");
const BADGE: usize = 24;
/// Width of the see-through outline that separates the badge from the logo.
const GAP: usize = 2;

/// Returns the taskbar icon and the plain app icon for the title bar.
pub fn stream_icons(width: u32, height: u32, rgba: &[u8]) -> Option<(ViewerIcon, ViewerIcon)> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || w != h || w > 256 || rgba.len() != w * h * 4 {
        return None;
    }
    let (side, _, logo) = crate::clipboard::decode_png_rgba(LOGO).ok()?;
    let side = side as usize;
    let mut out = logo;
    let badge = scale(rgba, w, BADGE);
    let start = side - BADGE;
    let badge_at = |x: usize, y: usize| {
        (x >= start && y >= start && x < side && y < side)
            .then(|| &badge[((y - start) * BADGE + (x - start)) * 4..][..4])
    };
    for y in start - GAP..side {
        for x in start - GAP..side {
            let near = (y - GAP..=y + GAP)
                .flat_map(|ny| (x - GAP..=x + GAP).map(move |nx| (nx, ny)))
                .filter(|(nx, ny)| nx.abs_diff(x).pow(2) + ny.abs_diff(y).pow(2) <= GAP * GAP)
                .filter_map(|(nx, ny)| badge_at(nx, ny))
                .map(|px| px[3])
                .max()
                .unwrap_or(0);
            let px = &mut out[(y * side + x) * 4..][..4];
            px[3] = (u16::from(px[3]) * u16::from(255 - near) / 255) as u8;
            if let Some(badge) = badge_at(x, y)
                && badge[3] > px[3]
            {
                px.copy_from_slice(badge);
            }
        }
    }
    Some((to_icon(side, out), to_icon(w, rgba.to_vec())))
}

fn to_icon(side: usize, mut pixels: Vec<u8>) -> ViewerIcon {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    ViewerIcon {
        side: side as u16,
        bgra: pixels,
    }
}

/// Resizes a square RGBA image, averaging the source pixels under each new one.
fn scale(rgba: &[u8], from: usize, to: usize) -> Vec<u8> {
    let step = from as f32 / to as f32;
    let overlap = |i: usize, cell: usize| {
        let (lo, hi) = (i as f32 * step, (i + 1) as f32 * step);
        (hi.min((cell + 1) as f32) - lo.max(cell as f32)).max(0.0)
    };
    let cells = |i: usize| {
        let last = (((i + 1) as f32 * step).ceil() as usize).min(from);
        (i as f32 * step) as usize..last
    };
    let mut out = Vec::with_capacity(to * to * 4);
    for y in 0..to {
        for x in 0..to {
            // Weighted by alpha so see-through pixels do not darken the edges.
            let (mut color, mut alpha, mut area) = ([0f32; 3], 0f32, 0f32);
            for sy in cells(y) {
                for sx in cells(x) {
                    let weight = overlap(y, sy) * overlap(x, sx);
                    let px = &rgba[(sy * from + sx) * 4..][..4];
                    let a = weight * f32::from(px[3]);
                    for (sum, value) in color.iter_mut().zip(px) {
                        *sum += a * f32::from(*value);
                    }
                    alpha += a;
                    area += weight;
                }
            }
            for sum in color {
                out.push(if alpha > 0.0 {
                    (sum / alpha).round() as u8
                } else {
                    0
                });
            }
            out.push((alpha / area).round() as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icon_sits_in_the_corner_of_the_logo() {
        let red = [200, 10, 20, 255].repeat(32 * 32);
        let (taskbar, title) = stream_icons(32, 32, &red).unwrap();
        assert_eq!((taskbar.side, title.side), (48, 32));
        let at = |x: usize, y: usize| taskbar.bgra[(y * 48 + x) * 4..][..4].to_vec();
        assert_eq!(at(47, 47), [20, 10, 200, 255]);
        assert_eq!(at(24, 24), [20, 10, 200, 255]);
        assert_eq!(at(23, 30)[3], 0);
        assert_eq!(at(22, 30)[3], 0);
        assert_eq!(at(21, 30)[3], 255);
        // The logo itself is still there.
        assert_eq!(at(24, 8)[3], 255);
        assert_eq!(title.bgra[..4], [20, 10, 200, 255]);
    }

    #[test]
    fn broken_icons_are_ignored() {
        assert!(stream_icons(0, 0, &[]).is_none());
        assert!(stream_icons(32, 32, &[0; 12]).is_none());
        assert!(stream_icons(32, 16, &[0; 32 * 16 * 4]).is_none());
    }
}
