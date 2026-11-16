//! The Clawie shrimp, drawn with terminal half blocks so the original pixel
//! silhouette stays recognizable without requiring terminal image support.
use crate::render::TerminalTheme;

// Sampled from the shared pixel shrimp asset; two rows make one terminal row.
const PIXELS: [&str; 14] = [
    "                  ",
    "              O   ",
    "              O  O",
    "                O ",
    "     OOOOO     O  ",
    "   OOOOOOOOOOOOOO ",
    "  OOOOOOOOOOOOOOO ",
    " OOOoOOoOOoOOOO   ",
    " OOOoOOoOOoOOO    ",
    " OOO  O O O O OO  ",
    "  OOO           OO",
    "   OOOOO          ",
    "    OO OO         ",
    "                  ",
];
fn color(pixel: u8, theme: TerminalTheme) -> Option<(u8, u8, u8)> {
    match (theme, pixel) {
        (TerminalTheme::Chrome, b'O') => Some((220, 223, 226)),
        (TerminalTheme::Chrome, b'o') => Some((151, 156, 162)),
        (TerminalTheme::ClawieRed, b'O') => Some((225, 76, 78)),
        (TerminalTheme::ClawieRed, b'o') => Some((156, 49, 51)),
        (TerminalTheme::Ocean, b'O') => Some((92, 175, 230)),
        (TerminalTheme::Ocean, b'o') => Some((55, 115, 165)),
        (TerminalTheme::Mint, b'O') => Some((112, 195, 157)),
        (TerminalTheme::Mint, b'o') => Some((65, 135, 105)),
        (TerminalTheme::Lavender, b'O') => Some((173, 150, 226)),
        (TerminalTheme::Lavender, b'o') => Some((115, 92, 165)),
        (_, b'O') => Some((237, 112, 45)),
        (_, b'o') => Some((179, 74, 34)),
        _ => None,
    }
}

pub fn terminal_lines(theme: TerminalTheme) -> Vec<String> {
    PIXELS
        .chunks_exact(2)
        .map(|pair| {
            let mut line = String::new();
            for (upper, lower) in pair[0].bytes().zip(pair[1].bytes()) {
                match (color(upper, theme), color(lower, theme)) {
                    (None, None) => line.push(' '),
                    (Some((r, g, b)), None) => {
                        line.push_str(&format!("\x1b[38;2;{r};{g};{b}m▀\x1b[0m"))
                    }
                    (None, Some((r, g, b))) => {
                        line.push_str(&format!("\x1b[38;2;{r};{g};{b}m▄\x1b[0m"))
                    }
                    (Some((r, g, b)), Some((br, bg, bb))) => line.push_str(&format!(
                        "\x1b[38;2;{r};{g};{b}m\x1b[48;2;{br};{bg};{bb}m▀\x1b[0m"
                    )),
                }
            }
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn shrimp_has_stable_cell_size_and_a_monochrome_chrome_palette() {
        use crate::render::TerminalTheme;
        let orange = super::terminal_lines(TerminalTheme::Emoji);
        let chrome = super::terminal_lines(TerminalTheme::Chrome);
        let red = super::terminal_lines(TerminalTheme::ClawieRed);
        assert_eq!(orange.len(), 7);
        assert!(super::PIXELS.iter().all(|row| row.len() == 18));
        assert!(orange.iter().any(|row| row.contains("38;2;237;112;45")));
        assert!(chrome.iter().any(|row| row.contains("38;2;220;223;226")));
        assert!(red.iter().any(|row| row.contains("38;2;225;76;78")));
        assert!(!chrome.iter().any(|row| row.contains("38;2;237;112;45")));
        for (theme, color) in [
            (TerminalTheme::Ocean, "38;2;92;175;230"),
            (TerminalTheme::Mint, "38;2;112;195;157"),
            (TerminalTheme::Lavender, "38;2;173;150;226"),
        ] {
            assert!(super::terminal_lines(theme).iter().any(|row| row.contains(color)));
            assert_eq!(TerminalTheme::parse(theme.as_str()), Some(theme));
        }
    }
}
