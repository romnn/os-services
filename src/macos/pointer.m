#import <AppKit/AppKit.h>
#include <dlfcn.h>
#include <math.h>
#include <stdbool.h>

// Whether the pointer shows, which the program in front can turn off. CoreGraphics
// has this function without a declaration that lasts: it is deprecated, and Apple
// names nothing in its place. A pointer without an answer shows.
bool guest_pointer_shows(void) {
    uint32_t (*is_visible)(void) = (uint32_t(*)(void))dlsym(RTLD_DEFAULT, "CGCursorIsVisible");
    return is_visible == NULL || is_visible() != 0;
}

// Draws the image of the pointer, whichever program has it, with `scale` pixels to
// a point. `pixels` is empty and has room for most x most of them; it gets rows of
// width * 4 bytes, premultiplied RGBA. False when macOS tells no image, or one
// that is larger.
bool guest_pointer_image(double scale, uint8_t *pixels, uint32_t most, uint32_t *width,
                         uint32_t *height, uint32_t *x, uint32_t *y) {
    @autoreleasepool {
        // Apple recommends it no more, and has no other way to the pointer of
        // another program.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        NSCursor *cursor = [NSCursor currentSystemCursor];
#pragma clang diagnostic pop
        NSImage *image = cursor.image;
        double wide = round(image.size.width * scale), high = round(image.size.height * scale);
        if (!(wide >= 1 && wide <= most && high >= 1 && high <= most)) return false;
        *width = (uint32_t)wide;
        *height = (uint32_t)high;
        // The pixel that points is inside the image, also when a program is wrong
        // about its own.
        *x = (uint32_t)fmin(fmax(cursor.hotSpot.x * scale, 0), wide - 1);
        *y = (uint32_t)fmin(fmax(cursor.hotSpot.y * scale, 0), high - 1);
        CGColorSpaceRef colors = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        CGContextRef bitmap = CGBitmapContextCreate(pixels, *width, *height, 8, *width * 4, colors,
                                                    (CGBitmapInfo)kCGImageAlphaPremultipliedLast);
        CGColorSpaceRelease(colors);
        if (bitmap == NULL) return false;
        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = [NSGraphicsContext graphicsContextWithCGContext:bitmap
                                                                                   flipped:NO];
        // This takes the representation that fits so many pixels.
        [image drawInRect:NSMakeRect(0, 0, wide, high)];
        [NSGraphicsContext restoreGraphicsState];
        CGContextRelease(bitmap);
        return true;
    }
}
