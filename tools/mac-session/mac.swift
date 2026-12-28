// What session.py needs to know of the Mac, and to do on it:
//
//	mac facts               the size of the screen, and what macOS lets a program do
//	mac window              shows a window in the middle of the screen that is red and
//	                        blue in turn, and says what the keyboard and the mouse do
//	mac pointer             where the pointer is, from 0 to 1 in both directions
//	mac pictures file png   says the size of each picture of an H.265 stream and its
//	                        color in the window, and saves the last one
//	mac lock                locks the screen
import AppKit
import VideoToolbox

struct Failure: Error { let text: String }

// say prints a line at once, which the reader of a pipe otherwise gets late.
func say(_ line: String) {
    print(line)
    fflush(stdout)
}

func facts() throws {
    guard let mode = CGDisplayCopyDisplayMode(CGMainDisplayID()) else { throw Failure(text: "no display is on") }
    let facts: [String: Any] = [
        "size": "\(mode.pixelWidth)x\(mode.pixelHeight)",
        "record the screen": CGPreflightScreenCaptureAccess(),
        "use the keyboard and the mouse": CGPreflightPostEventAccess(),
    ]
    say(String(decoding: try JSONSerialization.data(withJSONObject: facts), as: UTF8.self))
}

final class Window: NSWindow, NSWindowDelegate {
    func windowDidBecomeKey(_ notification: Notification) { say("focused") }
    func windowDidResignKey(_ notification: Notification) { say("not focused") }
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
    window.contentView?.wantsLayer = true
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
        isRed.toggle()
        window.contentView?.layer?.backgroundColor = NSColor(srgbRed: isRed ? 1 : 0, green: 0, blue: isRed ? 0 : 1, alpha: 1).cgColor
    }
    window.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
    withExtendedLifetime((monitor, timer)) { app.run() }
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

func pictures(_ path: String, _ png: String) throws {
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
            // Away from the middle, where the pointer clicks.
            let color = picture.colorAt(x: picture.pixelsWide * 2 / 5, y: picture.pixelsHigh * 2 / 5)
            let (red, blue) = (color?.redComponent ?? 0, color?.blueComponent ?? 0)
            let name = red > 0.6 && blue < 0.4 ? "red" : blue > 0.6 && red < 0.4 ? "blue" : "neither"
            say("\(picture.pixelsWide)x\(picture.pixelsHigh) \(name)")
            last = picture
        default: break
        }
    }
    try last?.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: png))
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

// windows says how many windows the process with this ID has on the screen.
func windows(of process: String) {
    let shown = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]] ?? []
    say("\(shown.filter { "\($0[kCGWindowOwnerPID as String] ?? "")" == process }.count)")
}

let arguments = CommandLine.arguments
do {
    switch arguments.dropFirst().first {
    case "facts": try facts()
    case "window": showWindow()
    case "pointer": try pointer()
    case "pictures" where arguments.count == 4: try pictures(arguments[2], arguments[3])
    case "lock": try lock()
    case "windows" where arguments.count == 3: windows(of: arguments[2])
    default: throw Failure(text: "usage: mac facts | window | pointer | pictures file png | lock | windows pid")
    }
} catch {
    FileHandle.standardError.write(Data("mac: \(error)\n".utf8))
    exit(1)
}
