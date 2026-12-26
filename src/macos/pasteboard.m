#import <AppKit/AppKit.h>

// 0 when the pasteboard holds nothing, 1 when it holds a secret, else 2.
// Password managers mark secrets with org.nspasteboard.ConcealedType so
// clipboard tools do not read or forward them.
int PasteboardCheck(void) {
    @autoreleasepool {
        NSArray<NSPasteboardType> *types = [[NSPasteboard generalPasteboard] types];
        // Without a list, nobody knows.
        if (types != nil && types.count == 0) return 0;
        return [types containsObject:@"org.nspasteboard.ConcealedType"] ? 1 : 2;
    }
}
