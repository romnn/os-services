// Core Audio converts the chosen input to the driver's mono stream.
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#include <dispatch/dispatch.h>
#include <stdbool.h>
#include <stdint.h>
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

OSStatus guest_microphone_start(AudioQueueRef *queue, CFStringRef uid, void *writer,
                                void (*send)(void *, const int16_t *, size_t)) {
    @autoreleasepool {
        AudioStreamBasicDescription format = {
            .mSampleRate = 48000,
            .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagsNativeEndian |
                            kAudioFormatFlagIsPacked,
            .mBytesPerPacket = sizeof(int16_t),
            .mFramesPerPacket = 1,
            .mBytesPerFrame = sizeof(int16_t),
            .mChannelsPerFrame = 1,
            .mBitsPerChannel = 16,
        };
        dispatch_queue_t serial = dispatch_queue_create("ipkvm-os-services.microphone", DISPATCH_QUEUE_SERIAL);
        OSStatus status = AudioQueueNewInputWithDispatchQueue(queue, &format, 0, serial,
            ^(AudioQueueRef input, AudioQueueBufferRef buffer, __unused const AudioTimeStamp *time,
              __unused UInt32 packets, __unused const AudioStreamPacketDescription *descriptions) {
                if (buffer->mAudioDataByteSize > 0) {
                    send(writer, buffer->mAudioData, buffer->mAudioDataByteSize / sizeof(int16_t));
                }
                if (AudioQueueEnqueueBuffer(input, buffer, 0, NULL) != noErr) {
                    send(writer, NULL, 0);
                }
            });
        if (status != noErr) {
            *queue = NULL;
            return status;
        }
        status = AudioQueueSetProperty(*queue, kAudioQueueProperty_CurrentDevice, &uid, sizeof(uid));
        if (status != noErr) return status;
        for (int i = 0; i < 8; i++) {
            AudioQueueBufferRef buffer;
            status = AudioQueueAllocateBuffer(*queue, 480 * sizeof(int16_t), &buffer);
            if (status != noErr) return status;
            status = AudioQueueEnqueueBuffer(*queue, buffer, 0, NULL);
            if (status != noErr) return status;
        }
        return AudioQueueStart(*queue, NULL);
    }
}

OSStatus guest_microphone_stop(AudioQueueRef queue) {
    return AudioQueueDispose(queue, true);
}
