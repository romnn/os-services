// A tap of Core Audio, for sound_tap.rs: it hears what all other programs play, and
// keeps that from the speakers while somebody reads it. It belongs to this
// process, and Core Audio ends it with the process. Compiled with ARC.
//
// A tap is read through an aggregate device, here one of the tap alone. The setup
// follows Chromium's:
// https://chromium.googlesource.com/chromium/src/+/refs/heads/main/media/audio/mac/catap_audio_input_stream.mm

#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static const Float64 kRate = 48000;
static const UInt32 kChannels = 2;
// 10 ms, as much as a packet has.
static const UInt32 kFrames = 480;
// One slot holds up to 4096 stereo frames, as in sound_tap.rs.
enum { kMostSounds = 8 };
typedef struct {
    UInt32 bytes;
    float samples[2 * 4096];
} GuestSoundBuffer;

static AudioObjectPropertyAddress global(AudioObjectPropertySelector selector) {
    return (AudioObjectPropertyAddress){selector, kAudioObjectPropertyScopeGlobal,
                                        kAudioObjectPropertyElementMain};
}

// What Core Audio calls this process, or kAudioObjectUnknown.
API_AVAILABLE(macos(15.0))
static AudioObjectID this_process(void) {
    pid_t pid = getpid();
    AudioObjectID process = kAudioObjectUnknown;
    UInt32 size = sizeof(process);
    AudioObjectPropertyAddress address = global(kAudioHardwarePropertyTranslatePIDToProcessObject);
    OSStatus status = AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, sizeof(pid),
                                                 &pid, &size, &process);
    return status == noErr ? process : kAudioObjectUnknown;
}

API_AVAILABLE(macos(15.0))
@interface GuestSoundTap : NSObject {
  @public
    AudioObjectID tap, device;
    AudioDeviceIOProcID reader;
    dispatch_queue_t queue;
    AudioObjectPropertyListenerBlock changed;
    // Only the serial queue writes. It signals once per queued buffer.
    GuestSoundBuffer sounds[kMostSounds];
    unsigned written, consumed;
    // Counts all arrivals, including those that replaced the newest one.
    atomic_uint_fast64_t pending;
    dispatch_semaphore_t ready;
    _Atomic(const char *) stopReason;
    atomic_bool changes;
}
@end

@implementation GuestSoundTap

- (instancetype)init {
    if ((self = [super init])) {
        queue = dispatch_queue_create("ipkvm-os-services.sound", DISPATCH_QUEUE_SERIAL);
        ready = dispatch_semaphore_create(0);
    }
    return self;
}

// Core Audio waits for this call. When the queue fills, replace only the
// newest buffer. The reader may already be copying the oldest one.
- (void)keep:(const AudioBufferList *)input {
    if (input == NULL || input->mNumberBuffers != 1 ||
        input->mBuffers[0].mNumberChannels != kChannels || input->mBuffers[0].mData == NULL ||
        input->mBuffers[0].mDataByteSize % (kChannels * sizeof(float)) != 0) {
        atomic_store(&stopReason, "Core Audio hands over sound of another kind");
    } else if (input->mBuffers[0].mDataByteSize > sizeof(sounds[0].samples)) {
        atomic_store(&stopReason, "Core Audio hands over too much at once");
    } else {
        bool replace = atomic_fetch_add(&pending, 1) >= kMostSounds;
        GuestSoundBuffer *sound = &sounds[(replace ? written - 1 : written) % kMostSounds];
        sound->bytes = input->mBuffers[0].mDataByteSize;
        memcpy(sound->samples, input->mBuffers[0].mData, sound->bytes);
        if (replace) return;
        written++;
    }
    dispatch_semaphore_signal(ready);
}

- (void)change {
    atomic_store(&changes, true);
}

- (BOOL)isAlive {
    UInt32 alive = 0, size = sizeof(alive);
    AudioObjectPropertyAddress address = global(kAudioDevicePropertyDeviceIsAlive);
    OSStatus status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &alive);
    return status == noErr && alive != 0;
}

// Whether its sound has the rate that it was set to, which another output can change.
- (BOOL)hasRate {
    Float64 rate = 0;
    UInt32 size = sizeof(rate);
    AudioObjectPropertyAddress address = global(kAudioDevicePropertyNominalSampleRate);
    OSStatus status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &rate);
    return status == noErr && rate == kRate;
}

- (OSStatus)createTap {
    AudioObjectID service = this_process();
    if (service == kAudioObjectUnknown) return kAudioHardwareBadObjectError;
    // By its name, as the program would not start on a macOS without the class.
    CATapDescription *description = [[NSClassFromString(@"CATapDescription") alloc]
        initStereoGlobalTapButExcludeProcesses:@[ @(service) ]];
    description.name = @"IP-KVM OS Services";
    description.privateTap = YES;
    // Not CATapMuted: with a tap that nobody reads any more, the speakers play.
    description.muteBehavior = CATapMutedWhenTapped;
    OSStatus status = AudioHardwareCreateProcessTap(description, &tap);
    if (status != noErr) return status;
    NSDictionary *aggregate = @{
        @kAudioAggregateDeviceNameKey : @"IP-KVM OS Services",
        @kAudioAggregateDeviceUIDKey : NSUUID.UUID.UUIDString,
        @kAudioAggregateDeviceIsPrivateKey : @YES,
        @kAudioAggregateDeviceTapAutoStartKey : @NO,
        @kAudioAggregateDeviceTapListKey : @[ @{
            @kAudioSubTapUIDKey : description.UUID.UUIDString,
            @kAudioSubTapDriftCompensationKey : @YES,
        } ],
    };
    status = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggregate, &device);
    if (status != noErr) return status;
    AudioObjectPropertyAddress address = global(kAudioDevicePropertyNominalSampleRate);
    status = AudioObjectSetPropertyData(device, &address, 0, NULL, sizeof(kRate), &kRate);
    if (status != noErr) return status;
    address = global(kAudioDevicePropertyBufferFrameSize);
    return AudioObjectSetPropertyData(device, &address, 0, NULL, sizeof(kFrames), &kFrames);
}

// Has the reader hand over the sound, also while nothing plays.
- (OSStatus)startReader {
    __weak GuestSoundTap *weak = self;
    changed = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
      (void)count, (void)addresses;
      // The look at the device is not for this queue, which hands over the sound.
      [weak change];
    };
    AudioObjectPropertyAddress alive = global(kAudioDevicePropertyDeviceIsAlive);
    AudioObjectPropertyAddress rate = global(kAudioDevicePropertyNominalSampleRate);
    OSStatus status = AudioObjectAddPropertyListenerBlock(device, &alive, queue, changed);
    if (status != noErr) return status;
    status = AudioObjectAddPropertyListenerBlock(device, &rate, queue, changed);
    if (status != noErr) return status;
    if (![self isAlive] || ![self hasRate]) return kAudioHardwareIllegalOperationError;
    status = AudioDeviceCreateIOProcIDWithBlock(
        &reader, device, queue,
        ^(const AudioTimeStamp *now, const AudioBufferList *input, const AudioTimeStamp *at,
          AudioBufferList *output, const AudioTimeStamp *due) {
          (void)now, (void)at, (void)output, (void)due;
          [self keep:input];
        });
    if (status != noErr) return status;
    return AudioDeviceStart(device, reader);
}

// dealloc can run on the queue that Core Audio waits for here. Try every
// release even if stopping the reader fails.
- (OSStatus)end {
    OSStatus status = noErr;
    if (reader != NULL) {
        status = AudioDeviceStop(device, reader);
        OSStatus destroyed = AudioDeviceDestroyIOProcID(device, reader);
        if (destroyed != noErr) status = destroyed;
    }
    if (changed != nil) {
        AudioObjectPropertyAddress alive = global(kAudioDevicePropertyDeviceIsAlive);
        AudioObjectPropertyAddress rate = global(kAudioDevicePropertyNominalSampleRate);
        AudioObjectRemovePropertyListenerBlock(device, &alive, queue, changed);
        AudioObjectRemovePropertyListenerBlock(device, &rate, queue, changed);
    }
    if (device != kAudioObjectUnknown) {
        OSStatus destroyed = AudioHardwareDestroyAggregateDevice(device);
        if (destroyed != noErr) status = destroyed;
    }
    if (tap != kAudioObjectUnknown) {
        OSStatus destroyed = AudioHardwareDestroyProcessTap(tap);
        if (destroyed != noErr) status = destroyed;
    }
    return status;
}

@end

// macOS has no public way to learn whether a program may record the sound, or to ask
// for it. A tap without the permission is silent and gives no error. And one that
// makes macOS ask waits for the answer, and breaks Core Audio in this process if
// there is none for a minute. So this uses the functions behind it, as Apple's own
// frameworks do. Without the one that tells, there is no tap, and nobody is asked.
static int (*preflight)(CFStringRef, CFDictionaryRef);
static void (*request)(CFStringRef, CFDictionaryRef, void (^)(BOOL));
static CFStringRef const kSound = CFSTR("kTCCServiceAudioCapture");

static void find_permissions(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      void *framework =
          dlopen("/System/Library/PrivateFrameworks/TCC.framework/TCC", RTLD_LAZY | RTLD_LOCAL);
      if (framework == NULL) return;
      preflight = dlsym(framework, "TCCAccessPreflight");
      request = dlsym(framework, "TCCAccessRequest");
    });
}

// Whether this program may record the sound. The answer is of the start of this
// program, unless macOS asked since then.
bool guest_sound_permitted(void) {
    find_permissions();
    return preflight && preflight(kSound, NULL) == 0;
}

// Makes macOS ask the user, unless it knows the answer, and hands it to answered,
// maybe on another thread. Nothing waits for it.
void guest_sound_ask(void (*answered)(bool)) {
    // macOS asks for the app that a program belongs to, and that app has to say why. It
    // can end a program that asks for one that does not, as a terminal.
    BOOL is_the_app = getppid() == 1 &&
        [NSBundle.mainBundle objectForInfoDictionaryKey:@"NSAudioCaptureUsageDescription"] != nil;
    bool permitted = guest_sound_permitted();
    if (permitted || !preflight || !request || !is_the_app) {
        answered(permitted);
        return;
    }
    request(kSound, NULL, ^(BOOL granted) {
      answered(granted);
    });
}

// Whether the user of this process is the one at the screen. With another one there,
// the sound is of that one.
bool guest_is_at_the_screen(void) {
    @autoreleasepool {
        NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
        return [session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue];
    }
}

// Starts a tap. The speakers are silent from here on. Returns NULL and writes the
// reason into error on failure. Only with the permission.
API_AVAILABLE(macos(15.0))
void *guest_sound_tap_start(char *error, size_t error_length) {
    @autoreleasepool {
        GuestSoundTap *sound = [GuestSoundTap new];
        OSStatus status = [sound createTap];
        if (status == noErr) status = [sound startReader];
        if (status == noErr) return (void *)CFBridgingRetain(sound);
        OSStatus ended = [sound end];
        if (ended != noErr) {
            snprintf(error, error_length, "Core Audio gives error %d and error %d while stopping",
                     (int)status, (int)ended);
        } else {
            snprintf(error, error_length, "Core Audio gives error %d", (int)status);
        }
        return NULL;
    }
}

// Copies the next buffer of the sound into samples, left and right in turn, waiting
// up to timeout_ms for one. Returns how many samples these are, 0 for a gap
// and -1 with the reason in error when the tap ended.
API_AVAILABLE(macos(15.0))
int64_t guest_sound_tap_next(void *handle, int32_t timeout_ms, float *samples, size_t most,
                             char *error, size_t error_length) {
    @autoreleasepool {
        GuestSoundTap *tap = (__bridge GuestSoundTap *)handle;
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, timeout_ms * NSEC_PER_MSEC);
        bool received = dispatch_semaphore_wait(tap->ready, deadline) == 0;
        const char *reason = atomic_load(&tap->stopReason);
        if (atomic_exchange(&tap->changes, false)) {
            if (![tap isAlive]) reason = "the output is gone";
            else if (![tap hasRate]) reason = "the sample rate changed";
        }
        if (reason != NULL) {
            snprintf(error, error_length, "%s", reason);
            return -1;
        }
        if (!received) return 0;
        GuestSoundBuffer *sound = &tap->sounds[tap->consumed % kMostSounds];
        UInt32 bytes = sound->bytes;
        if (bytes > most * sizeof(float)) {
            snprintf(error, error_length, "Core Audio hands over too much at once");
            return -1;
        }
        memcpy(samples, sound->samples, bytes);
        if (atomic_fetch_sub(&tap->pending, 1) > kMostSounds) {
            // We took one signal already. Leave just the newest buffer and
            // its signal, and report a gap before starting a fresh packet.
            for (unsigned i = 1; i < kMostSounds - 1; i++) {
                dispatch_semaphore_wait(tap->ready, DISPATCH_TIME_NOW);
            }
            tap->consumed += kMostSounds - 1;
            // The queue stays full until the writer finishes its last copy.
            dispatch_sync(tap->queue, ^{
              atomic_store(&tap->pending, 1);
            });
            return 0;
        }
        tap->consumed++;
        return bytes / sizeof(float);
    }
}

// Ends a tap. The speakers play again, unless this returns an error of Core Audio.
API_AVAILABLE(macos(15.0))
int32_t guest_sound_tap_stop(void *handle) {
    @autoreleasepool {
        return [(GuestSoundTap *)CFBridgingRelease(handle) end];
    }
}

// For tests, feed the queue one stereo frame at a time without opening a device.
API_AVAILABLE(macos(15.0))
void *guest_sound_tap_for_test(void) {
    return (void *)CFBridgingRetain([GuestSoundTap new]);
}

API_AVAILABLE(macos(15.0))
void guest_sound_tap_feed(void *handle, float sample) {
    float frame[] = {sample, -sample};
    AudioBufferList input = {1, {{kChannels, sizeof(frame), frame}}};
    [(__bridge GuestSoundTap *)handle keep:&input];
}
