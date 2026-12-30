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
#include <libproc.h>
#include <mach/mach_time.h>
#include <sys/proc_info.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <limits>
#include <memory>
#include <string>
#include <utility>

#include <aspl/Driver.hpp>

namespace {

// As in microphone.rs. Programs that want another rate get one from macOS.
constexpr UInt32 Rate = 48000;
constexpr const char* Version = "4";
constexpr AudioObjectPropertySelector Recorders = 'jkrc';
constexpr uid_t Stopped = static_cast<uid_t>(-1);
constexpr uid_t UnknownUser = static_cast<uid_t>(-2);

class Client : public aspl::Client
{
public:
    explicit Client(const aspl::ClientInfo& info) : aspl::Client(info), User(UserOf(info.ProcessID)) {}

    const uid_t User;
    std::atomic<bool> Recording {false};

private:
    static uid_t UserOf(pid_t pid)
    {
        proc_bsdshortinfo info {};
        const int size = sizeof(info);
        if (pid > 0 && proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, &info, size) == size) {
            return info.pbsi_uid;
        }
        return UnknownUser;
    }
};

class Clients : public aspl::ControlRequestHandler
{
    std::shared_ptr<aspl::Client> OnAddClient(const aspl::ClientInfo& info) override
    {
        return std::make_shared<Client>(info);
    }
};

// The voice between an output and the microphone. Both have the same clock, so a
// sample has the same time in both. The sound system calls each device on a thread
// of its own, which must never wait. Only the one client of the output writes.
class Voice : public aspl::IORequestHandler, public Clients
{
public:
    OSStatus OnStartIO() override
    {
        begin_.store(Never, std::memory_order_release);
        return kAudioHardwareNoError;
    }
    void OnStopIO() override { begin_.store(Never, std::memory_order_release); }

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
    Device(const std::shared_ptr<const aspl::Context>& context,
        const aspl::DeviceParameters& parameters, aspl::Direction direction)
        : aspl::Device(context, parameters), output_(direction == aspl::Direction::Output)
    {
        if (!output_) {
            RegisterCustomProperty(Recorders, [this]() -> CFStringRef {
                auto users = CFStringCreateMutable(nullptr, 0);
                for (const auto& client : GetClients()) {
                    const auto recorder = std::static_pointer_cast<Client>(client);
                    if (recorder->Recording && recorder->User != UnknownUser) {
                        CFStringAppendFormat(users, nullptr, CFSTR("%u "), recorder->User);
                    }
                }
                return users;
            });
        }
    }

    uid_t RunningUser() const { return user_.load(std::memory_order_acquire); }

protected:
    OSStatus StartIOImpl(UInt32 client, UInt32 others) override
    {
        // The sound system would mix two clients writing to the same output.
        if (output_ && others != 0) {
            return kAudioHardwareIllegalOperationError;
        }
        const auto status = aspl::Device::StartIOImpl(client, others);
        if (status == kAudioHardwareNoError) {
            SetRunning(client, true);
        }
        return status;
    }

    OSStatus StopIOImpl(UInt32 client, UInt32 others) override
    {
        const auto status = aspl::Device::StopIOImpl(client, others);
        if (status == kAudioHardwareNoError) {
            SetRunning(client, false);
        }
        return status;
    }

    OSStatus GetZeroTimeStampImpl(UInt32, Float64* sample, UInt64* host, UInt64* seed) override
    {
        const UInt64 seconds = mach_absolute_time() / second_;
        *sample = static_cast<Float64>(seconds * Rate);
        *host = seconds * second_;
        *seed = 1;
        return kAudioHardwareNoError;
    }

private:
    void SetRunning(UInt32 id, bool running)
    {
        const auto client = std::static_pointer_cast<Client>(GetClientByID(id));
        if (output_) {
            const auto user = client ? client->User : UnknownUser;
            user_.store(running ? user : Stopped, std::memory_order_release);
        } else if (client) {
            // A second account can start or stop while the input keeps running.
            client->Recording = running;
            NotifyPropertyChanged(Recorders);
        }
    }

    const bool output_;

    std::atomic<uid_t> user_ {Stopped};

    static UInt64 TicksOfASecond()
    {
        mach_timebase_info_data_t base;
        mach_timebase_info(&base);
        return 1000000000ull * base.denom / base.numer;
    }

    const UInt64 second_ = TicksOfASecond();
};

class Microphone : public aspl::IORequestHandler, public Clients
{
public:
    Microphone(std::shared_ptr<Device> output, std::shared_ptr<Device> roomOutput,
        std::shared_ptr<Voice> viewer, std::shared_ptr<Voice> room)
        : output_(std::move(output)), roomOutput_(std::move(roomOutput)),
          viewer_(std::move(viewer)), room_(std::move(room)) {}

    void OnReadClientInput(const std::shared_ptr<aspl::Client>& client,
        const std::shared_ptr<aspl::Stream>&,
        Float64,
        Float64 timestamp,
        void* bytes,
        UInt32 size) override
    {
        if (output_->RunningUser() != Stopped) {
            viewer_->Read(timestamp, bytes, size);
            return;
        }
        // A recording may outlive either a switch of console users or a service restart.
        const auto recording = std::static_pointer_cast<Client>(client);
        if (recording && recording->User != UnknownUser && roomOutput_->RunningUser() == recording->User) {
            room_->Read(timestamp, bytes, size);
            if (roomOutput_->RunningUser() == recording->User && output_->RunningUser() == Stopped) {
                return;
            }
        }
        std::fill_n(static_cast<Float32*>(bytes), size / sizeof(Float32), 0.0f);
    }

private:
    const std::shared_ptr<Device> output_, roomOutput_;
    const std::shared_ptr<Voice> viewer_;
    const std::shared_ptr<Voice> room_;
};

std::shared_ptr<Device> MakeDevice(const std::shared_ptr<aspl::Context>& context,
    const char* name, const char* uid, aspl::Direction direction)
{
    aspl::DeviceParameters parameters;
    parameters.Name = name;
    parameters.Manufacturer = "jetkvm-desktop";
    parameters.DeviceUID = uid;
    // Carry the version in ModelUID: Core Audio rejects
    // kAudioObjectPropertyFirmwareVersion on an AudioDevice without an AudioBox.
    parameters.ModelUID = std::string(uid) + ":" + Version;
    parameters.SampleRate = Rate;
    parameters.ChannelCount = 1;
    parameters.CanBeDefault = direction == aspl::Direction::Input;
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

    auto device = std::make_shared<Device>(context, parameters, direction);
    device->AddStreamAsync(stream);
    return device;
}

std::shared_ptr<Device> MakeOutput(const std::shared_ptr<aspl::Context>& context,
    const char* name,
    const char* uid,
    const std::shared_ptr<Voice>& voice)
{
    auto output = MakeDevice(context, name, uid, aspl::Direction::Output);
    output->SetIOHandler(voice);
    output->SetControlHandler(voice);
    output->SetIsHidden(true);
    return output;
}

std::shared_ptr<aspl::Driver> MakeDriver()
{
    // Its log would be written on the threads that must not wait.
    auto silent = std::make_shared<aspl::Tracer>(aspl::Tracer::Mode::Noop);
    auto context = std::make_shared<aspl::Context>(silent);
    auto plugin = std::make_shared<aspl::Plugin>(context);
    auto viewer = std::make_shared<Voice>();
    auto room = std::make_shared<Voice>();

    auto microphone = MakeDevice(context,
        "jetkvm-desktop",
        "com.jetkvm.os-services.microphone",
        aspl::Direction::Input);
    auto output = MakeOutput(context, "jetkvm-desktop voice", "com.jetkvm.os-services.voice", viewer);
    auto roomOutput = MakeOutput(context, "jetkvm-desktop room", "com.jetkvm.os-services.room", room);
    auto input = std::make_shared<Microphone>(output, roomOutput, viewer, room);
    microphone->SetControlHandler(input);
    microphone->SetIOHandler(input);

    plugin->AddDevice(microphone);
    plugin->AddDevice(output);
    plugin->AddDevice(roomOutput);
    return std::make_shared<aspl::Driver>(context, plugin);
}

} // namespace

// Info.plist names this function.
extern "C" __attribute__((visibility("default"))) void* make_microphone(
    CFAllocatorRef, CFUUIDRef type)
{
    try {
        if (type == nullptr || !CFEqual(type, kAudioServerPlugInTypeUUID)) {
            return nullptr;
        }
        // It is there for as long as the sound system.
        static const auto driver = MakeDriver();
        return driver ? driver->GetReference() : nullptr;
    } catch (...) {
        return nullptr;
    }
}
