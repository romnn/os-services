// The microphone through which programs on a Mac hear a viewer, as a plug-in of the
// sound system. It has two devices: the service plays the voice into an output that
// macOS shows to nobody, and programs record from the microphone. Nothing here leads
// to another device.
//
// An installed one outlives many versions of the service, so what the two agree on
// stays the same: the names of the devices, the rate, the one channel. A change of
// that is a new version, here and in macos.rs.
//
// driver.rs installs it, and build.rs builds it.

#include <CoreAudio/AudioServerPlugIn.h>
#include <mach/mach_time.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <limits>
#include <memory>

#include <aspl/Driver.hpp>

namespace {

// As in microphone.rs. Programs that want another rate get one from macOS.
constexpr UInt32 Rate = 48000;
constexpr const char* Version = "1";

// The voice between the two devices. Both have the same clock, so a sample has the
// same time in both. The sound system calls each device on a thread of its own, which
// must never wait. Only the one client of the output writes.
class Voice : public aspl::IORequestHandler, public aspl::ControlRequestHandler
{
public:
    // The service plays only while a viewer has its microphone on.
    OSStatus OnStartIO() override
    {
        begin_.store(Never);
        return kAudioHardwareNoError;
    }

    // Also when the service is killed.
    void OnStopIO() override { begin_.store(Never); }

    void OnWriteMixedOutput(const std::shared_ptr<aspl::Stream>&,
        Float64,
        Float64 timestamp,
        const void* bytes,
        UInt32 size) override
    {
        const auto samples = static_cast<const Float32*>(bytes);
        const auto count = size / sizeof(Float32);
        const auto first = static_cast<UInt64>(timestamp);
        const bool goesOn = begin_.load(std::memory_order_relaxed) != Never &&
                            end_.load(std::memory_order_relaxed) == first;
        // What is left from before a gap is another time's voice.
        if (!goesOn) {
            begin_.store(Never, std::memory_order_relaxed);
            std::atomic_thread_fence(std::memory_order_release);
            end_.store(first, std::memory_order_relaxed);
        }
        for (UInt64 i = 0; i < count; i++) {
            samples_[(first + i) % Length].store(samples[i], std::memory_order_relaxed);
        }
        end_.store(first + count, std::memory_order_release);
        if (!goesOn) {
            begin_.store(first, std::memory_order_release);
        }
    }

    // Gives silence for the whole request if any samples are missing or the voice
    // ends or starts anew while this reads it.
    void OnReadClientInput(const std::shared_ptr<aspl::Client>&,
        const std::shared_ptr<aspl::Stream>&,
        Float64,
        Float64 timestamp,
        void* bytes,
        UInt32 size) override
    {
        const auto samples = static_cast<Float32*>(bytes);
        const auto count = size / sizeof(Float32);
        const auto first = static_cast<UInt64>(timestamp);
        const auto begin = begin_.load(std::memory_order_acquire);
        const auto end = end_.load(std::memory_order_acquire);
        if (first < begin || first > end || count > end - first) {
            std::fill_n(samples, count, 0.0f);
            return;
        }
        for (UInt64 i = 0; i < count; i++) {
            samples[i] = samples_[(first + i) % Length].load(std::memory_order_relaxed);
        }
        std::atomic_thread_fence(std::memory_order_acquire);
        const bool isWhole = begin_.load(std::memory_order_relaxed) == begin &&
                             end_.load(std::memory_order_relaxed) <= first + Readable;
        if (!isWhole) {
            std::fill_n(samples, count, 0.0f);
        }
    }

private:
    static constexpr UInt64 Never = std::numeric_limits<UInt64>::max();
    static constexpr UInt64 Length = 65536;
    // What is older is not read, as the next samples may take its place meanwhile.
    static constexpr UInt64 Readable = Length / 2;

    std::array<std::atomic<Float32>, Length> samples_ {};
    // The times of the first sample since the last gap, and of the one after the last.
    std::atomic<UInt64> begin_ {Never};
    std::atomic<UInt64> end_ {0};
};

// A device whose clock is the one of the Mac: a sample has the number of samples since
// the Mac started as its time.
class Device : public aspl::Device
{
public:
    using aspl::Device::Device;

protected:
    OSStatus GetZeroTimeStampImpl(UInt32, Float64* sample, UInt64* host, UInt64* seed) override
    {
        const UInt64 seconds = mach_absolute_time() / second_;
        *sample = static_cast<Float64>(seconds * Rate);
        *host = seconds * second_;
        *seed = 1;
        return kAudioHardwareNoError;
    }

private:
    static UInt64 TicksOfASecond()
    {
        mach_timebase_info_data_t base;
        mach_timebase_info(&base);
        return 1000000000ull * base.denom / base.numer;
    }

    const UInt64 second_ = TicksOfASecond();
};

// The output plays the voice of one client, and refuses a second one: the sound system
// would mix the two.
class Output : public Device
{
public:
    using Device::Device;

protected:
    OSStatus StartIOImpl(UInt32 client, UInt32 others) override
    {
        return others == 0 ? Device::StartIOImpl(client, others)
                           : kAudioHardwareIllegalOperationError;
    }
};

template <class Kind>
std::shared_ptr<Kind> MakeDevice(const std::shared_ptr<aspl::Context>& context,
    const char* uid,
    aspl::Direction direction,
    const std::shared_ptr<Voice>& voice)
{
    aspl::DeviceParameters parameters;
    parameters.Name = "jetkvm-desktop";
    parameters.Manufacturer = "jetkvm-desktop";
    parameters.DeviceUID = uid;
    parameters.ModelUID = uid;
    parameters.FirmwareVersion = Version;
    parameters.SampleRate = Rate;
    parameters.ChannelCount = 1;
    parameters.CanBeDefaultForSystemSounds = false;

    aspl::StreamParameters stream;
    stream.Direction = direction;
    stream.Format = {
        .mSampleRate = Rate,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian |
                        kAudioFormatFlagIsPacked,
        .mBytesPerPacket = sizeof(Float32),
        .mFramesPerPacket = 1,
        .mBytesPerFrame = sizeof(Float32),
        .mChannelsPerFrame = 1,
        .mBitsPerChannel = 32,
    };

    auto device = std::make_shared<Kind>(context, parameters);
    device->AddStreamAsync(stream);
    device->SetIOHandler(voice);
    return device;
}

std::shared_ptr<aspl::Driver> MakeDriver()
{
    // Its log would be written on the threads that must not wait.
    auto silent = std::make_shared<aspl::Tracer>(aspl::Tracer::Mode::Noop);
    auto context = std::make_shared<aspl::Context>(silent);
    auto voice = std::make_shared<Voice>();
    auto microphone = MakeDevice<Device>(
        context, "com.jetkvm.os-services.microphone", aspl::Direction::Input, voice);
    // The service finds it by this name (macos.rs).
    auto output =
        MakeDevice<Output>(context, "com.jetkvm.os-services.voice", aspl::Direction::Output, voice);
    output->SetControlHandler(voice);
    output->SetIsHidden(true);
    output->SetCanBeDefaultDevice(false);

    auto plugin = std::make_shared<aspl::Plugin>(context);
    plugin->AddDevice(microphone);
    plugin->AddDevice(output);
    return std::make_shared<aspl::Driver>(context, plugin);
}

} // namespace

// Info.plist names this function.
extern "C" __attribute__((visibility("default"))) void* make_microphone(
    CFAllocatorRef, CFUUIDRef type)
{
    if (!CFEqual(type, kAudioServerPlugInTypeUUID)) {
        return nullptr;
    }
    // It is there for as long as the sound system.
    static const auto driver = MakeDriver();
    return driver->GetReference();
}
