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
    // The background shows through as far as the two differ. A pixel that inverts is
    // brighter on black.
    let inverts: Vec<bool> = both
        .clone()
        .map(|(black, white)| black[1] > white[1])
        .collect();
    let is_beside_one = |at: usize| {
        let (x, y) = (at % width, at / width);
        let near = |place: usize| place.saturating_sub(1)..=place + 1;
        near(y)
            .flat_map(|y| near(x).map(move |x| (x, y)))
            .any(|(x, y)| x < width && inverts.get(y * width + x) == Some(&true))
    };
    let pixel = |(at, (black, white)): (usize, (&[u8], &[u8]))| {
        let alpha = 255 - white[1].saturating_sub(black[1]);
        if inverts[at] {
            [0, 0, 0, 255]
        } else if alpha == 0 && is_beside_one(at) {
            [255; 4]
        } else {
            [black[2], black[1], black[0], alpha]
        }
    };
    both.enumerate().flat_map(pixel).collect()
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
