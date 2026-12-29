// The Mac keyboard sends auxiliary control events for playback and brightness.

#import <AppKit/AppKit.h>
#import <IOKit/hidsystem/IOLLEvent.h>
#import <IOKit/hidsystem/ev_keymap.h>
#include <stdbool.h>
#include <stdint.h>

bool guest_tap_media_key(CGEventSourceRef source, uint16_t usage) {
    int key;
    switch (usage) {
        case 0x6F: key = NX_KEYTYPE_BRIGHTNESS_UP; break;
        case 0x70: key = NX_KEYTYPE_BRIGHTNESS_DOWN; break;
        case 0xB5: key = NX_KEYTYPE_NEXT; break;
        case 0xB6: key = NX_KEYTYPE_PREVIOUS; break;
        case 0xCD: key = NX_KEYTYPE_PLAY; break;
        // macOS has no auxiliary key for stopping playback.
        default: return true;
    }
    @autoreleasepool {
        // Build both events before posting the press.
        CGEventRef events[2];
        const int states[] = {NX_KEYDOWN, NX_KEYUP};
        for (int i = 0; i < 2; i++) {
            NSEvent *event = [NSEvent otherEventWithType:NSEventTypeSystemDefined
                                                location:NSZeroPoint
                                           modifierFlags:(NSEventModifierFlags)(states[i] << 8)
                                               timestamp:0
                                            windowNumber:0
                                                 context:nil
                                                 subtype:NX_SUBTYPE_AUX_CONTROL_BUTTONS
                                                   data1:(key << 16) | (states[i] << 8)
                                                   data2:-1];
            events[i] = event.CGEvent;
            if (!events[i]) {
                return false;
            }
        }
        for (int i = 0; i < 2; i++) {
            CGEventSetSource(events[i], source);
            CGEventPost(kCGHIDEventTap, events[i]);
        }
        return true;
    }
}
