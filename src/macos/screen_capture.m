// Capture through ScreenCaptureKit, for screen_capture.rs. A stream of a
// display delivers NV12 (video range, BT.601) at the configured size with the
// pointer drawn in, unless that is turned off, so the encoder reads the frames
// without a conversion.
// Another one delivers the sound of the Mac. Compiled with ARC.

#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <mach/mach_time.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>

static const int64_t kWaitSeconds = 10;

// The buffers of sound that wait at most. Sound that comes late is worse than a
// gap.
static const NSUInteger kMostSounds = 4;

static void set_error(char *error, size_t length, NSString *text) {
    if (length == 0) return;
    const char *utf8 = text.UTF8String ?: "unknown error";
    strlcpy(error, utf8, length);
}

// Keeps the newest complete frame, or the newest sound. The stream calls it on
// its own queue; guest_capture_next takes what it keeps on the capture thread.
@interface GuestCaptureOutput : NSObject <SCStreamOutput, SCStreamDelegate> {
  @public
    NSCondition *condition;
    NSMutableArray *captured;
    NSString *stopReason;
}
@end

@implementation GuestCaptureOutput

- (instancetype)init {
    if ((self = [super init])) {
        condition = [NSCondition new];
        captured = [NSMutableArray new];
    }
    return self;
}

// Nothing comes after the end, also from a stream that goes on.
- (void)keep:(id)buffer atMost:(NSUInteger)most {
    [condition lock];
    if (stopReason == nil) {
        if (captured.count == most) [captured removeObjectAtIndex:0];
        [captured addObject:buffer];
        [condition signal];
    }
    [condition unlock];
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    if (!CMSampleBufferIsValid(sampleBuffer)) return;
    if (type != SCStreamOutputTypeScreen) {
        [self keep:(__bridge id)sampleBuffer atMost:kMostSounds];
        return;
    }
    // Idle and blank frames carry no new image.
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (!attachments || CFArrayGetCount(attachments) == 0) return;
    NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
    NSNumber *status = info[SCStreamFrameInfoStatus];
    if (status == nil || status.integerValue != SCFrameStatusComplete) return;
    if (CMSampleBufferGetImageBuffer(sampleBuffer)) [self keep:(__bridge id)sampleBuffer atMost:1];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [condition lock];
    [captured removeAllObjects];
    stopReason = error.localizedDescription ?: @"the capture stopped";
    [condition broadcast];
    [condition unlock];
}

@end

@interface GuestCapture : NSObject
@property(strong) SCStream *stream;
@property(strong) SCStreamConfiguration *config;
@property(strong) GuestCaptureOutput *output;
@property(strong) dispatch_queue_t queue;
// Under @synchronized(self): the start finished, or the caller stopped
// waiting for it.
@property BOOL startFinished;
@property BOOL abandoned;
@end

@implementation GuestCapture
@end

static SCDisplay *shareable_display(uint32_t display_id, char *error, size_t error_length) {
    __block SCShareableContent *content = nil;
    __block NSError *failure = nil;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [SCShareableContent
        getShareableContentExcludingDesktopWindows:NO
                               onScreenWindowsOnly:YES
                                 completionHandler:^(SCShareableContent *found, NSError *err) {
                                   content = found;
                                   failure = err;
                                   dispatch_semaphore_signal(done);
                                 }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, kWaitSeconds * NSEC_PER_SEC))) {
        set_error(error, error_length, @"ScreenCaptureKit did not list the displays");
        return nil;
    }
    if (content == nil) {
        set_error(error, error_length, failure.localizedDescription ?: @"no shareable content");
        return nil;
    }
    for (SCDisplay *display in content.displays) {
        if (display.displayID == display_id) return display;
    }
    set_error(error, error_length,
              [NSString stringWithFormat:@"display %u is not shareable", display_id]);
    return nil;
}

// Starts a stream of what the display shows, or of the sound. Returns NULL and
// writes the reason into error on failure.
static void *start_stream(SCDisplay *display, SCStreamConfiguration *config,
                          SCStreamOutputType type, char *error, size_t error_length) {
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display
                                                      excludingWindows:@[]];
    GuestCapture *capture = [GuestCapture new];
    capture.config = config;
    capture.output = [GuestCaptureOutput new];
    capture.queue = dispatch_queue_create("ipkvm-os-services.capture", DISPATCH_QUEUE_SERIAL);
    capture.stream = [[SCStream alloc] initWithFilter:filter
                                        configuration:config
                                             delegate:capture.output];
    NSError *added = nil;
    if (![capture.stream addStreamOutput:capture.output
                                    type:type
                      sampleHandlerQueue:capture.queue
                                   error:&added]) {
        set_error(error, error_length, added.localizedDescription ?: @"no stream output");
        return NULL;
    }
    // A start that finishes after the caller gave up stops the stream
    // then; the handler keeps the capture alive until it runs.
    __block NSError *failure = nil;
    dispatch_semaphore_t started = dispatch_semaphore_create(0);
    [capture.stream startCaptureWithCompletionHandler:^(NSError *err) {
      BOOL abandoned;
      @synchronized(capture) {
          capture.startFinished = YES;
          failure = err;
          abandoned = capture.abandoned;
      }
      if (abandoned && err == nil) {
          [capture.stream stopCaptureWithCompletionHandler:^(NSError *__unused e) {
            (void)capture;
          }];
      }
      dispatch_semaphore_signal(started);
    }];
    dispatch_semaphore_wait(started, dispatch_time(DISPATCH_TIME_NOW, kWaitSeconds * NSEC_PER_SEC));
    BOOL finished;
    @synchronized(capture) {
        finished = capture.startFinished;
        capture.abandoned = !finished;
    }
    if (!finished) {
        set_error(error, error_length, @"the capture did not start");
        return NULL;
    }
    if (failure != nil) {
        set_error(error, error_length, failure.localizedDescription);
        return NULL;
    }
    return (void *)CFBridgingRetain(capture);
}

// Starts a stream of the display at width x height pixels, for about fps
// frames a second. Returns NULL and writes the reason into error on failure.
void *guest_capture_start(uint32_t display_id, size_t width, size_t height, int32_t fps,
                          bool pointer, char *error, size_t error_length) {
    @autoreleasepool {
        SCDisplay *display = shareable_display(display_id, error, error_length);
        if (display == nil) return NULL;
        SCStreamConfiguration *config = [SCStreamConfiguration new];
        config.width = width;
        config.height = height;
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        // The encoder tells the viewer the same colors (encoder.c).
        config.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_601_4;
        config.colorSpaceName = kCGColorSpaceSRGB;
        config.showsCursor = pointer;
        // Shorter than the frames are apart: with exactly their spacing,
        // ScreenCaptureKit holds each frame of a display that refreshes at
        // fps for up to 3 ms and drops about one in ten. At 225 Hz it still
        // passes every second frame.
        config.minimumFrameInterval = CMTimeMake(6, fps * 7);
        // The stream writes into the buffers that no frame holds, and for a
        // moment there can be six: one on its way to the output, the one that
        // waits there, the one that the capture hands on, the one that this
        // replaces, the one that goes to the encoder, and the one before that.
        // Eight is the most that ScreenCaptureKit takes. Each step takes the
        // newest frame alone, so none waits behind another.
        config.queueDepth = 8;
        return start_stream(display, config, SCStreamOutputTypeScreen, error, error_length);
    }
}

// Draws the pointer into the frames from now on, or leaves it out. The stream goes
// on, and the frames that follow soon show it. One that cannot change ends, so that
// another takes over that begins as it should be.
void guest_capture_draw_pointer(void *handle, bool drawn) {
    @autoreleasepool {
        GuestCapture *capture = (__bridge GuestCapture *)handle;
        capture.config.showsCursor = drawn;
        [capture.stream updateConfiguration:capture.config
                          completionHandler:^(NSError *err) {
                            if (err == nil) return;
                            [capture.output stream:capture.stream didStopWithError:err];
                          }];
    }
}

// Starts a stream of what all programs on the Mac play. Returns NULL and writes
// the reason into error on failure.
API_AVAILABLE(macos(13.0))
void *guest_sound_start(char *error, size_t error_length) {
    @autoreleasepool {
        // A stream needs a display, but a filter that excludes nothing lets
        // the sound of the whole Mac through, whatever the display.
        SCDisplay *display = shareable_display(CGMainDisplayID(), error, error_length);
        if (display == nil) return NULL;
        // A stream without an output for the picture must keep the default
        // settings of the picture:
        // https://chromium.googlesource.com/chromium/src/+/refs/heads/main/media/audio/mac/audio_loopback_input_mac_impl.mm
        SCStreamConfiguration *config = [SCStreamConfiguration new];
        config.capturesAudio = YES;
        config.sampleRate = 48000;
        config.channelCount = 2;
        return start_stream(display, config, SCStreamOutputTypeAudio, error, error_length);
    }
}

// The newest complete frame, or the next buffer of the sound, waiting up to
// timeout_ms for one. Returns a retained sample buffer, or NULL when nothing
// arrived; then *stopped is 1 and error holds the reason if the stream ended.
void *guest_capture_next(void *handle, int32_t timeout_ms, int32_t *stopped, char *error,
                         size_t error_length) {
    @autoreleasepool {
        GuestCaptureOutput *output = ((__bridge GuestCapture *)handle).output;
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:timeout_ms / 1000.0];
        [output->condition lock];
        while (output->captured.count == 0 && output->stopReason == nil) {
            if (![output->condition waitUntilDate:deadline]) break;
        }
        id captured = output->captured.firstObject;
        if (captured != nil) [output->captured removeObjectAtIndex:0];
        NSString *reason = output->stopReason;
        [output->condition unlock];
        *stopped = captured == nil && reason != nil;
        if (*stopped) set_error(error, error_length, reason);
        return (void *)CFBridgingRetain(captured);
    }
}

// Copies a frame from guest_capture_next into an NV12 buffer with the given
// plane layout. Returns 0, or -1 when the frame is not width x height NV12.
int32_t guest_capture_copy(void *frame, uint8_t *dst, size_t dst_length, size_t width,
                           size_t height, size_t y_stride, size_t uv_offset, size_t uv_stride) {
    CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer((CMSampleBufferRef)frame);
    if (CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
        CVPixelBufferGetPlaneCount(pixels) != 2 ||
        CVPixelBufferGetWidthOfPlane(pixels, 0) < width ||
        CVPixelBufferGetHeightOfPlane(pixels, 0) < height ||
        uv_offset + (height / 2) * uv_stride > dst_length || height * y_stride > uv_offset) {
        return -1;
    }
    if (CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        return -1;
    }
    const uint8_t *y = CVPixelBufferGetBaseAddressOfPlane(pixels, 0);
    const uint8_t *uv = CVPixelBufferGetBaseAddressOfPlane(pixels, 1);
    size_t y_row = CVPixelBufferGetBytesPerRowOfPlane(pixels, 0);
    size_t uv_row = CVPixelBufferGetBytesPerRowOfPlane(pixels, 1);
    for (size_t row = 0; row < height; row++) {
        memcpy(dst + row * y_stride, y + row * y_row, width);
    }
    for (size_t row = 0; row < height / 2; row++) {
        memcpy(dst + uv_offset + row * uv_stride, uv + row * uv_row, width);
    }
    CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
    return 0;
}

// Whether a frame from guest_capture_next is NV12 of width x height.
bool guest_capture_has_size(void *frame, size_t width, size_t height) {
    CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer((CMSampleBufferRef)frame);
    return CVPixelBufferGetPixelFormatType(pixels) ==
               kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
           CVPixelBufferGetWidth(pixels) == width && CVPixelBufferGetHeight(pixels) == height;
}

// A frame like those from guest_capture_next, to try an encoder with. It is black,
// or the NV12 picture at nv12, whose rows have no gaps. NULL when macOS has none.
void *guest_capture_create(size_t width, size_t height, const uint8_t *nv12) {
    @autoreleasepool {
        NSDictionary *shared = @{(__bridge id)kCVPixelBufferIOSurfacePropertiesKey : @{}};
        CVPixelBufferRef pixels = NULL;
        CMVideoFormatDescriptionRef format = NULL;
        CMSampleBufferRef frame = NULL;
        CMSampleTimingInfo no_time = kCMTimingInfoInvalid;
        CVPixelBufferCreate(NULL, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                            (__bridge CFDictionaryRef)shared, &pixels);
        if (pixels == NULL) return NULL;
        CVPixelBufferLockBaseAddress(pixels, 0);
        for (size_t plane = 0; plane < 2; plane++) {
            uint8_t *row = CVPixelBufferGetBaseAddressOfPlane(pixels, plane);
            for (size_t rows = height >> plane; rows > 0; rows--) {
                if (nv12) {
                    memcpy(row, nv12, width);
                    nv12 += width;
                } else {
                    memset(row, plane == 0 ? 16 : 128, width);
                }
                row += CVPixelBufferGetBytesPerRowOfPlane(pixels, plane);
            }
        }
        CVPixelBufferUnlockBaseAddress(pixels, 0);
        CMVideoFormatDescriptionCreateForImageBuffer(NULL, pixels, &format);
        if (format) {
            CMSampleBufferCreateReadyWithImageBuffer(NULL, pixels, format, &no_time, &frame);
            CFRelease(format);
        }
        CVPixelBufferRelease(pixels);
        return frame;
    }
}

// When the display showed a frame from guest_capture_next, in microseconds of
// mach_absolute_time, or 0 if ScreenCaptureKit does not say.
uint64_t guest_capture_shown_us(void *frame) {
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray((CMSampleBufferRef)frame, false);
    NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
    NSNumber *shown = info[SCStreamFrameInfoDisplayTime];
    mach_timebase_info_data_t base;
    mach_timebase_info(&base);
    return shown.unsignedLongLongValue * base.numer / base.denom / NSEC_PER_USEC;
}

// Points samples to the sound in a buffer from guest_capture_next, where it
// stays until the buffer is released: stereo at 48 kHz in 32-bit floating-point
// numbers, all of the left channel before all of the right one. Returns the
// samples of each channel, 0 for a buffer without sound, or -1 and what the
// buffer has instead in error.
int64_t guest_sound_samples(void *sound, const float **samples, char *error, size_t error_length) {
    CMSampleBufferRef buffer = (CMSampleBufferRef)sound;
    CMItemCount frames = CMSampleBufferGetNumSamples(buffer);
    if (frames == 0) return 0;
    AudioStreamBasicDescription format = {0};
    CMFormatDescriptionRef description = CMSampleBufferGetFormatDescription(buffer);
    const AudioStreamBasicDescription *known =
        description ? CMAudioFormatDescriptionGetStreamBasicDescription(description) : NULL;
    if (known) format = *known;
    CMBlockBufferRef data = CMSampleBufferGetDataBuffer(buffer);
    size_t length = 0, in_one_piece = 0;
    char *bytes = NULL;
    bool ready = CMSampleBufferDataIsReady(buffer) && data &&
                 CMBlockBufferGetDataPointer(data, 0, &in_one_piece, &length, &bytes) ==
                     kCMBlockBufferNoErr &&
                 bytes;
    const AudioFormatFlags kind =
        kAudioFormatFlagIsFloat | kAudioFormatFlagIsBigEndian | kAudioFormatFlagIsNonInterleaved;
    if (ready && format.mFormatID == kAudioFormatLinearPCM &&
        (format.mFormatFlags & kind) == (kAudioFormatFlagIsFloat | kAudioFormatFlagIsNonInterleaved) &&
        format.mSampleRate == 48000 && format.mChannelsPerFrame == 2 &&
        format.mBitsPerChannel == 32 && format.mBytesPerFrame == sizeof(float) &&
        length == frames * 2 * sizeof(float) && in_one_piece == length &&
        (uintptr_t)bytes % sizeof(float) == 0) {
        *samples = (const float *)bytes;
        return frames;
    }
    snprintf(error, error_length,
             "macOS hands over sound of another kind: %.0f Hz, %u channels, %u bits, flags 0x%x, "
             "%ld frames in %zu bytes, %zu in one piece, %s",
             format.mSampleRate, format.mChannelsPerFrame, format.mBitsPerChannel,
             format.mFormatFlags, (long)frames, length, in_one_piece, ready ? "ready" : "not ready");
    return -1;
}

// Releases what guest_capture_next or guest_capture_create returned.
void guest_capture_release(void *captured) {
    CFRelease(captured);
}

// A requested pause waits for the actual completion, even if the KVM has
// already timed out and switched to HDMI. The handler owns the capture and
// calls the Rust completion exactly once.
void guest_capture_pause(void *handle, void *context, void (*done)(void *, int32_t)) {
    @autoreleasepool {
        GuestCapture *capture = CFBridgingRelease(handle);
        [capture.stream stopCaptureWithCompletionHandler:^(NSError *err) {
          (void)capture;
          // The display can disappear before our request reaches the stream.
          BOOL stopped = err == nil || ([err.domain isEqualToString:SCStreamErrorDomain] &&
                                        err.code == SCStreamErrorAttemptToStopStreamState);
          done(context, stopped);
        }];
    }
}
