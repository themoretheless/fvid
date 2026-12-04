import Foundation
import CoreMediaIO
import CoreMedia
import CoreVideo
import IOSurface
import Security

// CMIO owns the cross-process sample queue. Only a same-team signed FVid host
// may feed this device; at most one asynchronous consumption request is active.
final class CameraSink: NSObject, CMIOExtensionStreamSource {
    private(set) var stream: CMIOExtensionStream!
    private let output: CameraStream
    private let queue: DispatchQueue
    private var timer: DispatchSourceTimer?
    private var generation: UInt64 = 0
    private var pending = false
    private var running = false
    private let fps: Int32
    static let expectedHostIdentifier = "org.fvid.camera"
    var formats: [CMIOExtensionStreamFormat] { output.formats }

    init(output: CameraStream, fps: Int32, queue: DispatchQueue) {
        self.output = output; self.fps = fps; self.queue = queue
        super.init()
        stream = CMIOExtensionStream(localizedName: "FVid Input",
            streamID: UUID(uuidString: "5F7C9644-4C14-4BF0-9858-F82FC39DF449")!,
            direction: .sink, clockType: .hostTime, source: self)
    }
    var availableProperties: Set<CMIOExtensionProperty> {
        [.streamActiveFormatIndex, .streamFrameDuration, .streamSinkBufferQueueSize, .streamSinkBuffersRequiredForStartup]
    }
    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let result = CMIOExtensionStreamProperties(dictionary: [:])
        result.activeFormatIndex = 0
        result.frameDuration = CMTime(value: 1, timescale: fps)
        result.sinkBufferQueueSize = 3
        result.sinkBuffersRequiredForStartup = 1
        return result
    }
    func setStreamProperties(_ properties: CMIOExtensionStreamProperties) throws {
        if let index = properties.activeFormatIndex, index != 0 { throw CameraError.invalidFormat }
        if let duration = properties.frameDuration,
            CMTimeCompare(duration, CMTime(value: 1, timescale: fps)) != 0 { throw CameraError.invalidFormat }
        if let size = properties.sinkBufferQueueSize, size != 3 { throw CameraError.invalidFormat }
        if let count = properties.sinkBuffersRequiredForStartup, count != 1 { throw CameraError.invalidFormat }
    }
    static func isAuthorizedSignature(clientIdentifier: String?, clientTeam: String?, extensionTeam: String?) -> Bool {
        guard clientIdentifier == expectedHostIdentifier,
              let team = extensionTeam, !team.isEmpty,
              team.unicodeScalars.allSatisfy({ ("A"..."Z").contains($0) || ("0"..."9").contains($0) }) else {
            return false
        }
        return clientTeam == team
    }
    private static func isAuthorizedProducer(_ client: CMIOExtensionClient) -> Bool {
        if #available(macOS 13.0, *) {
            if let signingID = client.signingID, signingID != expectedHostIdentifier {
                return false
            }
        }
        var selfCode: SecCode?
        guard SecCodeCopySelf([], &selfCode) == errSecSuccess, let selfCode else { return false }
        var selfStatic: SecStaticCode?
        guard SecCodeCopyStaticCode(selfCode, [], &selfStatic) == errSecSuccess, let selfStatic else { return false }
        var selfDict: CFDictionary?
        guard SecCodeCopySigningInformation(selfStatic, SecCSFlags(rawValue: kSecCSSigningInformation), &selfDict) == errSecSuccess,
              let selfInfo = selfDict as? [String: Any],
              let selfTeam = selfInfo[kSecCodeInfoTeamIdentifier as String] as? String,
              selfTeam.unicodeScalars.allSatisfy({ ("A"..."Z").contains($0) || ("0"..."9").contains($0) }),
              !selfTeam.isEmpty else { return false }
        var guestCode: SecCode?
        let attrs = [kSecGuestAttributePid: NSNumber(value: client.pid)] as CFDictionary
        guard SecCodeCopyGuestWithAttributes(nil, attrs, [], &guestCode) == errSecSuccess, let guestCode else { return false }
        let reqText = "identifier \"\(expectedHostIdentifier)\" and anchor apple generic and certificate leaf[subject.OU] = \"\(selfTeam)\"" as CFString
        var requirement: SecRequirement?
        guard SecRequirementCreateWithString(reqText, [], &requirement) == errSecSuccess, let requirement else { return false }
        guard SecCodeCheckValidity(guestCode, [], requirement) == errSecSuccess else { return false }
        var guestStatic: SecStaticCode?
        guard SecCodeCopyStaticCode(guestCode, [], &guestStatic) == errSecSuccess, let guestStatic else { return false }
        var guestDict: CFDictionary?
        guard SecCodeCopySigningInformation(guestStatic, SecCSFlags(rawValue: kSecCSSigningInformation), &guestDict) == errSecSuccess,
              let guestInfo = guestDict as? [String: Any] else { return false }
        return isAuthorizedSignature(
            clientIdentifier: guestInfo[kSecCodeInfoIdentifier as String] as? String,
            clientTeam: guestInfo[kSecCodeInfoTeamIdentifier as String] as? String,
            extensionTeam: selfTeam
        )
    }
    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool {
        let active = stream.streamingClients
        guard active.isEmpty || (active.count == 1 && active.first == client) else { return false }
        return Self.isAuthorizedProducer(client)
    }
    func startStream() throws {
        guard let client = stream.streamingClients.first,
              stream.streamingClients.count == 1,
              Self.isAuthorizedProducer(client) else { throw CameraError.invalidFrame }
        guard !running else { return }
        running = true
        pending = false
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .nanoseconds((1_000_000_000 + Int(fps) - 1) / Int(fps)))
        timer.setEventHandler { [weak self] in self?.consume() }
        self.timer = timer
        timer.resume()
    }
    func stopStream() throws { stop() }
    func disconnected(_ client: CMIOExtensionClient) {
        if stream.streamingClients.isEmpty || stream.streamingClients.contains(client) { stop() }
    }
    private func stop() {
        running = false; pending = false; generation &+= 1
        timer?.cancel(); timer = nil
    }
    private func consume() {
        guard running, !pending,
              stream.streamingClients.count == 1,
              let client = stream.streamingClients.first else { return }
        pending = true
        let requestGeneration = generation
        stream.consumeSampleBuffer(from: client) { [weak self] sample, sequence, discontinuity, _, error in
            guard let self else { return }
            self.queue.async {
                guard self.running, self.generation == requestGeneration else { return }
                self.pending = false
                guard error == nil, let sample else { return }
                do {
                    let bytes = try Self.copyBGRA(sample, width: self.output.width, height: self.output.height)
                    let now = CMClockGetTime(CMClockGetHostTimeClock())
                    let ns = CMTimeConvertScale(now, timescale: 1_000_000_000, method: .default).value
                    guard ns >= 0 else { throw CameraError.invalidFrame }
                    if try self.output.submit(bgra: bytes, hostTime: UInt64(ns), discontinuity: discontinuity) {
                        self.stream.notifyScheduledOutputChanged(CMIOExtensionScheduledOutput(
                            sequenceNumber: sequence, hostTimeInNanoseconds: UInt64(ns)))
                    }
                } catch {
                    NSLog("FVid rejected input frame: %@", String(describing: error))
                }
            }
        }
    }
    static func copyBGRA(_ sample: CMSampleBuffer, width: Int, height: Int) throws -> Data {
        guard width > 0, height > 0, width <= 4096, height <= 4096,
              CMSampleBufferIsValid(sample), CMSampleBufferDataIsReady(sample),
              let image = CMSampleBufferGetImageBuffer(sample),
              !CVPixelBufferIsPlanar(image), CVPixelBufferGetPlaneCount(image) == 0,
              CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA,
              CVPixelBufferGetWidth(image) == width, CVPixelBufferGetHeight(image) == height else { throw CameraError.invalidFrame }
        let stride = CVPixelBufferGetBytesPerRow(image)
        guard stride >= width * 4, stride <= 65_536 else { throw CameraError.invalidFrame }
        let requiredBytes = (height - 1) * stride + width * 4
        guard CVPixelBufferGetDataSize(image) >= requiredBytes else { throw CameraError.invalidFrame }
        if let surface = CVPixelBufferGetIOSurface(image)?.takeUnretainedValue() {
            guard IOSurfaceGetAllocSize(surface) >= requiredBytes else { throw CameraError.invalidFrame }
        }
        guard CVPixelBufferLockBaseAddress(image, .readOnly) == kCVReturnSuccess else { throw CameraError.invalidFrame }
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(image) else { throw CameraError.invalidFrame }
        var bytes = Data(count: width * height * 4)
        bytes.withUnsafeMutableBytes { output in
            for row in 0..<height {
                output.baseAddress!.advanced(by: row * width * 4).copyMemory(
                    from: base.advanced(by: row * stride), byteCount: width * 4)
            }
        }
        return bytes
    }
}
