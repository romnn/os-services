//! The image of a pointer, from what Windows draws of it on black and on white.
//!
//! Windows has three kinds of pointers: with an alpha, with a mask, and with pixels
//! that invert what is below, as the text pointer has. Drawn on the two backgrounds,
//! all of them tell what they are.
//!
//! An image cannot invert, so such a pixel gets black here, with white around it. That
//! is seen on light and on dark.

/// The pixels of a `Shape`, from blue, green, red and an unused byte of each pixel on
/// both backgrounds.
pub fn image(on_black: &[u8], on_white: &[u8], width: usize) -> Vec<u8> {
    let both = on_black.chunks_exact(4).zip(on_white.chunks_exact(4));
    let mut pixels = vec![[0; 4]; both.len()];
    for (at, (black, white)) in both.enumerate() {
        // With alpha the white background adds the same amount to each
        // channel. An XOR mask can subtract or change just one channel.
        let added = |i: usize| i16::from(white[i]) - i16::from(black[i]);
        let through = added(0);
        if through < 0 || through != added(1) || through != added(2) {
            pixels[at] = [0, 0, 0, 255];
            outline(&mut pixels, width, at);
        } else if through < 255 {
            pixels[at] = [black[2], black[1], black[0], 255 - through as u8];
        }
    }
    pixels.into_flattened()
}

/// Only clear pixels get the outline. A color drawn later covers it too.
fn outline(pixels: &mut [[u8; 4]], width: usize, at: usize) {
    let (x, y) = (at % width, at / width);
    let height = pixels.len() / width;
    for row in y.saturating_sub(1)..(y + 2).min(height) {
        for column in x.saturating_sub(1)..(x + 2).min(width) {
            let pixel = &mut pixels[row * width + column];
            if pixel[3] == 0 {
                *pixel = [255; 4];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_keep_their_alpha() {
        // White, gray at half the alpha, and nothing, each with its color and what the
        // background adds.
        let pixels = [(255_u8, 0), (64, 127), (0, 255)];
        let drawn = |is_white: bool| -> Vec<u8> {
            let color = |(color, through)| color + if is_white { through } else { 0 };
            pixels
                .into_iter()
                .flat_map(|pixel| [color(pixel); 4])
                .collect()
        };
        let image = image(&drawn(false), &drawn(true), 3);
        assert_eq!(image, [255, 255, 255, 255, 64, 64, 64, 128, 0, 0, 0, 0]);
    }

    /// Red and blue XOR masks both leave green untouched.
    #[test]
    fn colored_xor_pixels_stay_visible() {
        for black in [[0, 0, 255, 0], [255, 0, 0, 0], [0, 0, 64, 0]] {
            let white = black.map(|color| 255 - color);
            assert_eq!(image(&black, &white, 1), [0, 0, 0, 255]);
        }
    }

    #[test]
    fn the_outline_spares_colors_on_both_sides_and_stops_at_the_edge() {
        // A red XOR pixel at the end of the first row, between two blue pixels.
        let mut black = [0; 6 * 4];
        black[4] = 255;
        black[10] = 255;
        black[20] = 255;
        let mut white = [255; 6 * 4];
        white[4..8].copy_from_slice(&black[4..8]);
        white[10] = 0;
        white[20..24].copy_from_slice(&black[20..24]);
        let blue = [0, 0, 255, 255];
        let expected = [[0; 4], blue, [0, 0, 0, 255], [0; 4], [255; 4], blue];
        assert_eq!(image(&black, &white, 3), expected.as_flattened());
    }

    /// The text pointer of Windows is made of such pixels.
    #[test]
    fn a_pixel_that_inverts_is_black_in_white() {
        let mut on_black = vec![0; 5 * 4 * 4];
        on_black[7 * 4..8 * 4].fill(255);
        let on_white: Vec<u8> = on_black.iter().map(|color| 255 - color).collect();
        let image = image(&on_black, &on_white, 5);
        let seen: String = image
            .chunks_exact(4)
            .map(|pixel| match pixel {
                [0, 0, 0, 255] => '#',
                [255, 255, 255, 255] => 'o',
                [0, 0, 0, 0] => '.',
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(seen, ".ooo..o#o..ooo......");
    }
}
