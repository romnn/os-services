// What session.py needs to know of the Mac, and to do on it:
//
//	mac facts               the size and the rate of the screen, and what macOS lets a program do
//	mac window              shows a window in the middle of the screen that is red and
//	                        blue in turn, and says what the keyboard and the mouse do;
//	                        its standard input changes the pointer over it, and
//	                        holds the color still
//	mac pointer             where the pointer is, from 0 to 1 in both directions
//	mac pictures file place png
//	                        says the size of each picture of an H.265 stream and its
//	                        color at this place, from 0 to 1 in both directions, and
//	                        saves the last one
//	mac shape png           the colors of the upper and the lower half of an image
//	mac lock                locks the screen
//	mac asleep              whether the display is asleep
//	mac unplug              takes all displays away until its standard input ends, or
//	                        says that this Mac is unable to
//	mac running uid         whether any program has started this device
//	mac listen uid file     records from a microphone until its input ends, 16 bits on
//	                        one channel at 48 kHz. The file has the start time and,
//	                        for each part, its end time and samples in Base64.
import AppKit
import AVFoundation
import CoreAudio
import VideoToolbox

struct Failure: Error { let text: String }
// Unable is what this Mac cannot do, which says nothing about the service.
struct Unable: Error { let text: String }

// say prints a line at once, which the reader of a pipe otherwise gets late.
func say(_ line: String) {
    print(line)
    fflush(stdout)
}

func facts() throws {
    guard let mode = CGDisplayCopyDisplayMode(CGMainDisplayID()), let screen = NSScreen.screens.first else {
        throw Failure(text: "no display is on")
    }
    let isFixed = screen.minimumRefreshInterval == screen.maximumRefreshInterval
    let facts: [String: Any] = [
        "size": "\(mode.pixelWidth)x\(mode.pixelHeight)",
        "scale": Double(mode.pixelWidth) / Double(mode.width),
        // Zero for a display without a rate of its own.
        "refresh rate": String(Int(isFixed ? mode.refreshRate.rounded() : 0)),
        "record the screen": CGPreflightScreenCaptureAccess(),
        "use the keyboard and the mouse": CGPreflightPostEventAccess(),
        "use a microphone": AVCaptureDevice.authorizationStatus(for: .audio) == .authorized,
    ]
    say(String(decoding: try JSONSerialization.data(withJSONObject: facts), as: UTF8.self))
}

final class Window: NSWindow, NSWindowDelegate {
    func windowDidBecomeKey(_ notification: Notification) { say("focused") }
    func windowDidResignKey(_ notification: Notification) { say("not focused") }
}

// Content is what the window has in it, and the pointer over it.
final class Content: NSView {
    var pointer = NSCursor.arrow
    var isStill = false
    override func resetCursorRects() { addCursorRect(bounds, cursor: pointer) }

    // take does what a line of the standard input says.
    func take(_ line: String) {
        switch line {
        case "own pointer": pointer = flag()
        case "arrow": pointer = .arrow
        case "hide the pointer": NSCursor.hide()
        case "show the pointer": NSCursor.unhide()
        case "still": isStill = true
        case "blink": isStill = false
        default: say("no such line: \(line)")
        }
        window?.invalidateCursorRects(for: self)
    }
}

// flag is a pointer with green over white, which are no colors of the window.
func flag() -> NSCursor {
    let image = NSImage(size: NSSize(width: 40, height: 30), flipped: false) { rect in
        let (lower, upper) = rect.divided(atDistance: rect.height / 2, from: .minYEdge)
        NSColor.white.setFill()
        lower.fill()
        NSColor(srgbRed: 0, green: 1, blue: 0, alpha: 1).setFill()
        upper.fill()
        return true
    }
    return NSCursor(image: image, hotSpot: NSPoint(x: 5, y: 7))
}

func showWindow() {
    let app = NSApplication.shared
    app.setActivationPolicy(.regular)
    let screen = NSScreen.screens[0].frame
    let window = Window(
        contentRect: screen.insetBy(dx: screen.width / 4, dy: screen.height / 4), styleMask: .titled,
        backing: .buffered, defer: false)
    window.level = .floating
    window.delegate = window
    let content = Content()
    window.contentView = content
    content.wantsLayer = true
    let input: NSEvent.EventTypeMask = [.keyDown, .flagsChanged, .leftMouseUp]
    let monitor = NSEvent.addLocalMonitorForEvents(matching: input) { event in
        let names: [(NSEvent.ModifierFlags, String)] = [
            (.control, "control"), (.option, "option"), (.shift, "shift"), (.command, "command"),
        ]
        let held = names.filter { event.modifierFlags.contains($0.0) }.map(\.1).joined(separator: "+")
        switch event.type {
        case .keyDown:
            say("key [\(held)] \(event.characters ?? "")")
            // The window has no use for a key, and macOS would beep.
            return nil
        case .flagsChanged: say("holds [\(held)]")
        default: say("clicked")
        }
        return event
    }
    var isRed = false
    let timer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { _ in
        if content.isStill { return }
        isRed.toggle()
        window.contentView?.layer?.backgroundColor = NSColor(srgbRed: isRed ? 1 : 0, green: 0, blue: isRed ? 0 : 1, alpha: 1).cgColor
    }
    Thread.detachNewThread {
        while let line = readLine() { DispatchQueue.main.async { content.take(line) } }
    }
    let resized = NotificationCenter.default.addObserver(
        forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main
    ) { _ in
        guard let screen = NSScreen.screens.first?.frame else { return }
        let frame = window.frameRect(forContentRect: screen.insetBy(dx: screen.width / 4, dy: screen.height / 4))
        window.setFrame(frame, display: true)
    }
    window.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
    withExtendedLifetime((monitor, timer, resized)) { app.run() }
}

func pointer() throws {
    guard let place = CGEvent(source: nil)?.location else { throw Failure(text: "the pointer is nowhere") }
    let screen = CGDisplayBounds(CGMainDisplayID())
    say("\((place.x - screen.minX) / (screen.width - 1)) \((place.y - screen.minY) / (screen.height - 1))")
}

// units splits a stream at its start codes, 00 00 01.
func units(_ stream: Data) -> [Data] {
    var units: [Data] = []
    var rest = stream[...]
    while let code = rest.range(of: Data([0, 0, 1])) {
        units.append(rest[..<code.lowerBound])
        rest = rest[code.upperBound...]
    }
    // Before the first one is nothing, and zeros at the end belong to the next code.
    return (units + [rest]).dropFirst().map { Data($0.reversed().drop { $0 == 0 }.reversed()) }
}

func decoder(_ parameters: [Data]) throws -> (CMVideoFormatDescription, VTDecompressionSession) {
    let sets = parameters.map { $0 as NSData }
    var format: CMFormatDescription?
    var session: VTDecompressionSession?
    let status = withExtendedLifetime(sets) {
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            allocator: nil, parameterSetCount: sets.count,
            parameterSetPointers: sets.map { $0.bytes.assumingMemoryBound(to: UInt8.self) },
            parameterSetSizes: sets.map(\.length), nalUnitHeaderLength: 4, extensions: nil,
            formatDescriptionOut: &format)
    }
    if let format {
        VTDecompressionSessionCreate(
            allocator: nil, formatDescription: format, decoderSpecification: nil,
            imageBufferAttributes: [kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA] as CFDictionary,
            outputCallback: nil, decompressionSessionOut: &session)
    }
    guard let format, let session else { throw Failure(text: "macOS does not decode the video: \(status)") }
    // Read the stream's description before the decoder converts the picture to RGB.
    for (key, expected) in [
        (kCMFormatDescriptionExtension_ColorPrimaries, kCMFormatDescriptionColorPrimaries_ITU_R_709_2),
        (kCMFormatDescriptionExtension_TransferFunction, kCMFormatDescriptionTransferFunction_sRGB),
        (kCMFormatDescriptionExtension_YCbCrMatrix, kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4),
    ] {
        let value = CMFormatDescriptionGetExtension(format, extensionKey: key) as? String
        guard value == (expected as String) else {
            throw Failure(text: "expected \(key) to be \(expected), got \(value ?? "no value")")
        }
    }
    if CMFormatDescriptionGetExtension(format, extensionKey: kCMFormatDescriptionExtension_FullRangeVideo) as? Bool == true {
        throw Failure(text: "expected video range, got full range")
    }
    return (format, session)
}

// decode returns the picture of a unit, or nil when macOS cannot decode it.
func decode(_ unit: Data, _ format: CMVideoFormatDescription, _ session: VTDecompressionSession) throws -> CGImage? {
    var data = withUnsafeBytes(of: UInt32(unit.count).bigEndian) { Data($0) } + unit
    var block: CMBlockBuffer?
    var sample: CMSampleBuffer?
    var size = data.count
    var picture: CGImage?
    try data.withUnsafeMutableBytes { bytes in
        CMBlockBufferCreateWithMemoryBlock(
            allocator: nil, memoryBlock: bytes.baseAddress, blockLength: size, blockAllocator: kCFAllocatorNull,
            customBlockSource: nil, offsetToData: 0, dataLength: size, flags: 0, blockBufferOut: &block)
        CMSampleBufferCreateReady(
            allocator: nil, dataBuffer: block, formatDescription: format, sampleCount: 1, sampleTimingEntryCount: 0,
            sampleTimingArray: nil, sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample)
        guard let sample else { throw Failure(text: "no sample for a picture") }
        // Without a flag, it calls back before it returns.
        VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            _, _, image, _, _ in
            if let image { VTCreateCGImageFromCVPixelBuffer(image, options: nil, imageOut: &picture) }
        }
    }
    return picture
}

func pictures(_ path: String, _ place: Double, _ png: String) throws {
    var parameters: [Data] = []
    var open: (CMVideoFormatDescription, VTDecompressionSession)?
    var last: NSBitmapImageRep?
    for unit in units(try Data(contentsOf: URL(fileURLWithPath: path))) {
        switch (unit.first ?? 0) >> 1 & 0x3F {
        case 32...34:
            parameters.append(unit)
            if parameters.count == 3 {
                open = try decoder(parameters)
                parameters = []
            }
        // The Mac's encoder makes one slice of each picture.
        case 0..<32:
            guard let (format, session) = open else { throw Failure(text: "the video begins without its parameters") }
            guard let image = try decode(unit, format, session) else { continue }
            let picture = NSBitmapImageRep(cgImage: image)
            let color = picture.colorAt(
                x: Int(Double(picture.pixelsWide) * place), y: Int(Double(picture.pixelsHigh) * place))
            let parts = [color?.redComponent, color?.greenComponent, color?.blueComponent].map { $0 ?? 0 }
            // In Display P3 even pure sRGB red has some green and blue.
            // Allow for compression while checking that both stay near zero.
            let strong = zip(["red", "green", "blue"], parts).filter { $0.1 > 0.9 }.map { $0.0 }
            let name = strong.count == 1 && parts.filter({ $0 < 0.1 }).count == 2 ? strong[0] : "neither"
            say("\(picture.pixelsWide)x\(picture.pixelsHigh) \(name)")
            last = picture
        default: break
        }
    }
    try last?.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: png))
}

// shape says the size of an image, and the colors of its two halves.
func shape(_ png: String) throws {
    guard let image = NSBitmapImageRep(data: try Data(contentsOf: URL(fileURLWithPath: png))) else {
        throw Failure(text: "no image: \(png)")
    }
    let halves = [1, 3].map { quarter in
        let color = image.colorAt(x: image.pixelsWide / 2, y: image.pixelsHigh * quarter / 4)
        let parts = [color?.redComponent, color?.greenComponent, color?.blueComponent, color?.alphaComponent]
        return parts.map { ($0 ?? 0) > 0.6 ? "1" : ($0 ?? 0) < 0.4 ? "0" : "?" }.joined()
    }
    say("\(image.pixelsWide)x\(image.pixelsHigh) \(halves.joined(separator: " "))")
}

// lock does what the item of the Apple menu does, for which there is no public
// function.
func lock() throws {
    let login = dlopen("/System/Library/PrivateFrameworks/login.framework/Versions/Current/login", RTLD_NOW)
    guard let login, let function = dlsym(login, "SACLockScreenImmediate") else {
        throw Failure(text: "this macOS locks in another way")
    }
    let status = unsafeBitCast(function, to: (@convention(c) () -> Int32).self)()
    guard status == 0 else { throw Failure(text: "the screen does not lock: \(status)") }
}

func onlineDisplays() throws -> [CGDirectDisplayID] {
    var displays = [CGDirectDisplayID](repeating: 0, count: 16)
    var count: UInt32 = 0
    let error = CGGetOnlineDisplayList(UInt32(displays.count), &displays, &count)
    guard error == .success else { throw Failure(text: "macOS lists no displays: \(error.rawValue)") }
    return Array(displays.prefix(Int(count)))
}

// unplug disconnects all displays, as pulling their cables does. There is no public
// function for it. macOS connects them again when this program ends.
func unplug() throws {
    typealias Enable = @convention(c) (CGDisplayConfigRef?, CGDirectDisplayID, Bool) -> CGError
    guard let function = dlsym(dlopen(nil, RTLD_NOW), "CGSConfigureDisplayEnabled") else {
        throw Unable(text: "this macOS disconnects no display")
    }
    let enable = unsafeBitCast(function, to: Enable.self)
    var change: CGDisplayConfigRef?
    let begun = CGBeginDisplayConfiguration(&change)
    guard begun == .success else { throw Failure(text: "macOS takes no change of the displays: \(begun.rawValue)") }
    for display in try onlineDisplays() {
        let error = enable(change, display, false)
        guard error == .success else {
            CGCancelDisplayConfiguration(change)
            throw Unable(text: "macOS keeps the display: \(error.rawValue)")
        }
    }
    let error = CGCompleteDisplayConfiguration(change, .forAppOnly)
    guard error == .success else { throw Unable(text: "macOS keeps the displays: \(error.rawValue)") }
    let left = try onlineDisplays()
    guard left.isEmpty else { throw Unable(text: "macOS says that it still has the displays \(left)") }
    say("unplugged")
    while readLine() != nil {}
}

// windows says how many windows the process with this ID has on the screen.
func windows(of process: String) {
    let shown = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]] ?? []
    say("\(shown.filter { "\($0[kCGWindowOwnerPID as String] ?? "")" == process }.count)")
}

// ask gets a property of a sound object, in the place of a value.
func ask<Value>(
    _ object: AudioObjectID, _ selector: AudioObjectPropertySelector, _ value: Value, about name: String? = nil
) throws -> Value {
    var address = AudioObjectPropertyAddress(
        mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
    var value = value
    var size = UInt32(MemoryLayout<Value>.size)
    let status: OSStatus
    if let name {
        var qualifier = name as CFString
        let length = UInt32(MemoryLayout<CFString>.size)
        status = AudioObjectGetPropertyData(object, &address, length, &qualifier, &size, &value)
    } else {
        status = AudioObjectGetPropertyData(object, &address, 0, nil, &size, &value)
    }
    guard status == 0 else { throw Failure(text: "the sound system does not say \(selector): \(status)") }
    return value
}

func microphone(_ uid: String) throws -> AudioObjectID {
    let system = AudioObjectID(kAudioObjectSystemObject)
    let device = try ask(
        system, kAudioHardwarePropertyTranslateUIDToDevice, AudioObjectID(kAudioObjectUnknown), about: uid)
    guard device != kAudioObjectUnknown else { throw Failure(text: "no microphone: \(uid)") }
    return device
}

// listen records from the first channel of the microphone with this UID.
func listen(_ uid: String, _ path: String) throws {
    let device = try microphone(uid)
    let rate = try ask(device, kAudioDevicePropertyNominalSampleRate, Float64(0))
    guard rate == 48000 else { throw Failure(text: "the microphone runs at \(rate) Hz") }

    // When the last sample of each part was recorded, and the part.
    var parts: [[Any]] = []
    var procedure: AudioDeviceIOProcID?
    let queue = DispatchQueue(label: "listen")
    let made = AudioDeviceCreateIOProcIDWithBlock(&procedure, device, queue) { _, input, time, _, _ in
        let buffer = input.pointee.mBuffers
        guard let data = buffer.mData?.assumingMemoryBound(to: Float32.self) else { return }
        let count = Int(buffer.mDataByteSize) / MemoryLayout<Float32>.size
        let samples = stride(from: 0, to: count, by: Int(buffer.mNumberChannels)).map {
            Int16(max(-1, min(1, data[$0])) * 32767)
        }
        let now = Date().timeIntervalSince1970
        let hostNow = Double(AudioConvertHostTimeToNanos(mach_absolute_time()))
        let hostStart = Double(AudioConvertHostTimeToNanos(time.pointee.mHostTime))
        let end = now + (hostStart - hostNow) / 1e9 + Double(samples.count) / rate
        parts.append([end, samples.withUnsafeBytes { Data($0) }.base64EncodedString()])
        if parts.count == 1 { say("records") }
    }
    let started = Date().timeIntervalSince1970
    guard made == 0, AudioDeviceStart(device, procedure) == 0 else { throw Failure(text: "nothing records") }
    // Until nobody has anything more to say.
    while readLine() != nil {}
    AudioDeviceStop(device, procedure)
    try queue.sync {
        let recording: [String: Any] = ["started": started, "parts": parts]
        try JSONSerialization.data(withJSONObject: recording).write(to: URL(fileURLWithPath: path))
    }
}

let arguments = CommandLine.arguments
do {
    switch arguments.dropFirst().first {
    case "facts": try facts()
    case "window": showWindow()
    case "pointer": try pointer()
    case "pictures" where arguments.count == 5:
        guard let place = Double(arguments[3]) else { throw Failure(text: "no place: \(arguments[3])") }
        try pictures(arguments[2], place, arguments[4])
    case "shape" where arguments.count == 3: try shape(arguments[2])
    case "lock": try lock()
    case "asleep": say("\(CGDisplayIsAsleep(CGMainDisplayID()) != 0)")
    case "unplug": try unplug()
    case "windows" where arguments.count == 3: windows(of: arguments[2])
    case "running" where arguments.count == 3:
        let running = try ask(microphone(arguments[2]), kAudioDevicePropertyDeviceIsRunningSomewhere, UInt32(0))
        say(running == 0 ? "idle" : "running")
    case "listen" where arguments.count == 4: try listen(arguments[2], arguments[3])
    default: throw Failure(text: "usage: mac facts | window | pointer | pictures file place png | shape png | lock | asleep | unplug | windows pid | running uid | listen uid file")
    }
} catch let unable as Unable {
    say("unable: \(unable.text)")
} catch {
    FileHandle.standardError.write(Data("mac: \(error)\n".utf8))
    exit(1)
}
