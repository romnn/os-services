#import <AppKit/AppKit.h>

// Counts the changes of the owner. A program becomes the owner when it copies
// something.
long PasteboardChanges(void) {
    @autoreleasepool {
        return [[NSPasteboard generalPasteboard] changeCount];
    }
}

// 0 when the pasteboard holds nothing, 1 when it holds a secret, 2 when it holds
// something else, and -1 when it does not tell.
// Password managers mark secrets with org.nspasteboard.ConcealedType so
// clipboard tools do not read or forward them.
int PasteboardCheck(void) {
    @autoreleasepool {
        NSArray<NSPasteboardType> *types = [[NSPasteboard generalPasteboard] types];
        if (types == nil) return -1;
        if (types.count == 0) return 0;
        return [types containsObject:@"org.nspasteboard.ConcealedType"] ? 1 : 2;
    }
}
