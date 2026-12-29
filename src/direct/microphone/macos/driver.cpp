// The service plays the viewer and the room into separate hidden outputs.
// Programs record from the microphone. Only the service can open the real
// input with the user's permission.
//
// An installed one outlives many versions of the service, so what the two agree on
// stays the same: the names of the devices, the rate, the one channel. A change of
// that is a new version, here and in macos.rs.
//
// driver.rs installs it, and build.rs builds it.

#include <CoreAudio/AudioServerPlugIn.h>
#include <mach/mach_time.h>
#include <time.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <limits>
#include <memory>
#include <utility>

#include <aspl/Driver.hpp>

namespace {

// As in microphone.rs. Programs that want another rate get one from macOS.
constexpr UInt32 Rate = 48000;
constexpr const char* Version = "2";
constexpr AudioObjectPropertySelector RecordingProperty = 'recd';

// The voice between the two devices. Both have the same clock, so a sample has the
// same time in both. The sound system calls each device on a thread of its own, which
// must never wait. Only the one client of the output writes.
class Voice : public aspl::IORequestHandler, public aspl::ControlRequestHandler
{
public:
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
    void Read(Float64 timestamp, void* bytes, UInt32 size) const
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

// All programs share the input buffers. A connection invalidates the whole
// recording, so closing the last connection never enables a running recording.
class Recording : public aspl::ControlRequestHandler
{
public:
    explicit Recording(const Device& device) : device_(device) {}

    OSStatus OnStartIO() override
    {
        const auto began = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000;
        auto state = state_.load();
        while (state != Blocked && !state_.compare_exchange_weak(state, state | began)) {}
        return kAudioHardwareNoError;
    }

    void OnStopIO() override
    {
        state_.fetch_and(Closed);
    }

    void SetRoom(CFStringRef allowed)
    {
        if (CFEqual(allowed, CFSTR("1"))) {
            if ((state_.fetch_and(~Closed) & Closed) == 0) {
                return;
            }
        } else {
            if (state_.exchange(Blocked) == Blocked) {
                return;
            }
        }
        device_.NotifyPropertyChanged(RecordingProperty);
    }

    CFStringRef Since() const
    {
        const auto state = state_.load();
        const auto since = (state & Closed) ? std::numeric_limits<UInt64>::max() : state;
        return CFStringCreateWithFormat(nullptr, nullptr, CFSTR("%llu"), since);
    }

    UInt64 RoomSince() const
    {
        const auto state = state_.load();
        return (state & Closed) ? 0 : state;
    }

private:
    // At driver startup, keep the start time while the service checks for
    // viewers. A viewer explicitly discards that time for the whole recording.
    static constexpr UInt64 Unconfirmed = 1ull << 63;
    static constexpr UInt64 Blocked = 1ull << 62;
    static constexpr UInt64 Closed = Unconfirmed | Blocked;
    std::atomic<UInt64> state_ {Unconfirmed};
    const Device& device_;
};

class Room : public Voice
{
public:
    explicit Room(std::shared_ptr<Recording> recording) : recording_(std::move(recording)) {}

    OSStatus OnStartIO() override
    {
        const auto since = recording_->RoomSince();
        if (since == 0) {
            return kAudioHardwareIllegalOperationError;
        }
        Voice::OnStartIO();
        since_.store(since);
        return kAudioHardwareNoError;
    }

    bool Read(UInt64 since, Float64 timestamp, void* bytes, UInt32 size) const
    {
        if (since != since_.load()) {
            return false;
        }
        Voice::Read(timestamp, bytes, size);
        return since == recording_->RoomSince();
    }

private:
    const std::shared_ptr<Recording> recording_;
    std::atomic<UInt64> since_ {0};
};

class Microphone : public aspl::IORequestHandler
{
public:
    Microphone(std::shared_ptr<Recording> recording, std::shared_ptr<Voice> viewer,
        std::shared_ptr<Room> room)
        : recording_(std::move(recording)), viewer_(std::move(viewer)), room_(std::move(room)) {}

    void OnReadClientInput(const std::shared_ptr<aspl::Client>&,
        const std::shared_ptr<aspl::Stream>&,
        Float64,
        Float64 timestamp,
        void* bytes,
        UInt32 size) override
    {
        const auto since = recording_->RoomSince();
        if (since == 0 || !room_->Read(since, timestamp, bytes, size)) {
            viewer_->Read(timestamp, bytes, size);
        }
    }

private:
    const std::shared_ptr<Recording> recording_;
    const std::shared_ptr<Voice> viewer_;
    const std::shared_ptr<Room> room_;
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
    aspl::Direction direction)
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
        .mReserved = 0,
    };

    auto device = std::make_shared<Kind>(context, parameters);
    device->AddStreamAsync(stream);
    return device;
}

std::shared_ptr<Output> MakeOutput(const std::shared_ptr<aspl::Context>& context,
    const char* uid, const std::shared_ptr<Voice>& voice)
{
    auto output = MakeDevice<Output>(context, uid, aspl::Direction::Output);
    output->SetIOHandler(voice);
    output->SetControlHandler(voice);
    output->SetIsHidden(true);
    output->SetCanBeDefaultDevice(false);
    return output;
}

std::shared_ptr<aspl::Driver> MakeDriver()
{
    // Its log would be written on the threads that must not wait.
    auto silent = std::make_shared<aspl::Tracer>(aspl::Tracer::Mode::Noop);
    auto context = std::make_shared<aspl::Context>(silent);
    auto microphone = MakeDevice<Device>(
        context, "com.jetkvm.os-services.microphone", aspl::Direction::Input);
    auto recording = std::make_shared<Recording>(*microphone);
    auto viewer = std::make_shared<Voice>();
    auto room = std::make_shared<Room>(recording);
    microphone->SetIOHandler(std::make_shared<Microphone>(recording, viewer, room));
    microphone->SetControlHandler(recording);
    microphone->RegisterCustomProperty(
        RecordingProperty, *recording, &Recording::Since, &Recording::SetRoom);

    auto plugin = std::make_shared<aspl::Plugin>(context);
    plugin->AddDevice(microphone);
    plugin->AddDevice(MakeOutput(context, "com.jetkvm.os-services.voice", viewer));
    plugin->AddDevice(MakeOutput(context, "com.jetkvm.os-services.room", room));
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
