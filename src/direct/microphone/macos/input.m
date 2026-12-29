// The direct service records the chosen input. Core Audio converts it to the
// mono stream of the driver, including when a headset has a different rate.
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#include <dispatch/dispatch.h>
#include <stdbool.h>
#include <unistd.h>

bool guest_microphone_permitted(void) {
    @autoreleasepool {
        AVAuthorizationStatus status = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        if (status == AVAuthorizationStatusAuthorized) return true;
        // A terminal can lack the required usage description. Only the installed
        // app asks, and nothing waits for the user to answer.
        if (status == AVAuthorizationStatusNotDetermined && getppid() == 1 &&
            [NSBundle.mainBundle objectForInfoDictionaryKey:@"NSMicrophoneUsageDescription"]) {
            static dispatch_once_t once;
            dispatch_once(&once, ^{
                [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                                         completionHandler:^(BOOL granted) {
                    if (!granted) NSLog(@"To use this Mac’s microphone, allow Microphone in Privacy & Security.");
                }];
            });
        }
        return false;
    }
}

bool guest_microphone_running(AudioQueueRef queue) {
    UInt32 running = 0;
    UInt32 size = sizeof(running);
    return AudioQueueGetProperty(queue, kAudioQueueProperty_IsRunning, &running, &size) == noErr && running != 0;
}

OSStatus guest_microphone_start(AudioQueueRef *queue, CFStringRef uid, void *writer,
                                void (*send)(void *, const float *, size_t)) {
    @autoreleasepool {
        AudioStreamBasicDescription format = {
            .mSampleRate = 48000,
            .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagsNativeFloatPacked,
            .mBytesPerPacket = sizeof(float),
            .mFramesPerPacket = 1,
            .mBytesPerFrame = sizeof(float),
            .mChannelsPerFrame = 1,
            .mBitsPerChannel = 32,
        };
        dispatch_queue_t serial = dispatch_queue_create("ipkvm-os-services.microphone", DISPATCH_QUEUE_SERIAL);
        OSStatus status = AudioQueueNewInputWithDispatchQueue(queue, &format, 0, serial,
            ^(AudioQueueRef input, AudioQueueBufferRef buffer, __unused const AudioTimeStamp *time,
              __unused UInt32 packets, __unused const AudioStreamPacketDescription *descriptions) {
                send(writer, buffer->mAudioData, buffer->mAudioDataByteSize / sizeof(float));
                AudioQueueEnqueueBuffer(input, buffer, 0, NULL);
            });
        if (status != noErr) return status;
        status = AudioQueueSetProperty(*queue, kAudioQueueProperty_CurrentDevice, &uid, sizeof(uid));
        if (status != noErr) return status;
        for (int i = 0; i < 3; i++) {
            AudioQueueBufferRef buffer;
            status = AudioQueueAllocateBuffer(*queue, 480 * sizeof(float), &buffer);
            if (status != noErr) return status;
            status = AudioQueueEnqueueBuffer(*queue, buffer, 0, NULL);
            if (status != noErr) return status;
        }
        return AudioQueueStart(*queue, NULL);
    }
}
