//! Taskbar icon of a streamed app: its own icon with the Yest KVM logo in the corner.

use kvm_stream::ViewerIcon;
use kvm_window_mgr::scale_rgba;

const LOGO: &[u8] = include_bytes!("../../kvm-ui/assets/yest-app-icon-48.png");
const SIDE: usize = 48;
const BADGE: usize = 24;
/// Width of the see-through outline that separates the logo from the app icon.
const GAP: usize = 2;

/// Returns the taskbar icon and the plain app icon for the title bar.
pub fn stream_icons(width: u32, height: u32, rgba: &[u8]) -> Option<(ViewerIcon, ViewerIcon)> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || w != h || w > 256 || rgba.len() != w * h * 4 {
        return None;
    }
    let (logo_w, logo_h, logo) = crate::clipboard::decode_png_rgba(LOGO).ok()?;
    let badge = scale_rgba(&logo, (logo_w as usize, logo_h as usize), BADGE);
    let mut out = scale_rgba(rgba, (w, h), SIDE);
    let start = SIDE - BADGE;
    let badge_at = |x: usize, y: usize| {
        (x >= start && y >= start && x < SIDE && y < SIDE)
            .then(|| &badge[((y - start) * BADGE + (x - start)) * 4..][..4])
    };
    for y in start - GAP..SIDE {
        for x in start - GAP..SIDE {
            let near = (y - GAP..=y + GAP)
                .flat_map(|ny| (x - GAP..=x + GAP).map(move |nx| (nx, ny)))
                .filter(|(nx, ny)| nx.abs_diff(x).pow(2) + ny.abs_diff(y).pow(2) <= GAP * GAP)
                .filter_map(|(nx, ny)| badge_at(nx, ny))
                .map(|px| px[3])
                .max()
                .unwrap_or(0);
            let px = &mut out[(y * SIDE + x) * 4..][..4];
            px[3] = (u16::from(px[3]) * u16::from(255 - near) / 255) as u8;
            if let Some(badge) = badge_at(x, y)
                && badge[3] > px[3]
            {
                px.copy_from_slice(badge);
            }
        }
    }
    Some((to_icon(SIDE, out), to_icon(w, rgba.to_vec())))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_sits_in_the_corner_of_the_app_icon() {
        let red = [200, 10, 20, 255].repeat(32 * 32);
        let (taskbar, title) = stream_icons(32, 32, &red).unwrap();
        assert_eq!((taskbar.side, title.side), (48, 32));
        let at = |x: usize, y: usize| taskbar.bgra[(y * 48 + x) * 4..][..4].to_vec();
        assert_eq!(at(0, 0), [20, 10, 200, 255]);
        assert_eq!(at(20, 36), [20, 10, 200, 255]);
        // See-through outline, then the white logo tile.
        assert_eq!(at(23, 36)[3], 0);
        assert_eq!(at(27, 44), [255, 255, 255, 255]);
        assert_eq!(title.bgra[..4], [20, 10, 200, 255]);
    }

    #[test]
    fn broken_icons_are_ignored() {
        assert!(stream_icons(0, 0, &[]).is_none());
        assert!(stream_icons(32, 32, &[0; 12]).is_none());
        assert!(stream_icons(32, 16, &[0; 32 * 16 * 4]).is_none());
    }
}
