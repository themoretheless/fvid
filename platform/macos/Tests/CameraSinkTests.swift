import Foundation
import CoreMedia
import CoreVideo

@main struct CameraSinkTests {
    static func main() throws {
        var image: CVPixelBuffer?
        let attributes = [kCVPixelBufferBytesPerRowAlignmentKey: 64] as CFDictionary
        let status = CVPixelBufferCreate(kCFAllocatorDefault, 3, 2, kCVPixelFormatType_32BGRA, attributes, &image)
        guard status == kCVReturnSuccess, let image else { fatalError("create pixel buffer: \(status)") }
        precondition(CVPixelBufferGetBytesPerRow(image) > 12)
        precondition(CVPixelBufferLockBaseAddress(image, []) == kCVReturnSuccess)
        let base = CVPixelBufferGetBaseAddress(image)!
        for row in 0..<2 {
            memset(base.advanced(by: row * CVPixelBufferGetBytesPerRow(image)), 0xee, CVPixelBufferGetBytesPerRow(image))
            for x in 0..<12 {
                base.storeBytes(of: UInt8(row * 12 + x), toByteOffset: row * CVPixelBufferGetBytesPerRow(image) + x, as: UInt8.self)
            }
        }
        CVPixelBufferUnlockBaseAddress(image, [])
        var format: CMVideoFormatDescription?
        precondition(CMVideoFormatDescriptionCreateForImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: image,
            formatDescriptionOut: &format) == noErr)
        var timing = CMSampleTimingInfo(duration: CMTime(value: 1, timescale: 30),
            presentationTimeStamp: .zero, decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        precondition(CMSampleBufferCreateReadyWithImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: image,
            formatDescription: format!, sampleTiming: &timing, sampleBufferOut: &sample) == noErr)
        let data = try CameraSink.copyBGRA(sample!, width: 3, height: 2)
        precondition(data == Data((0..<24).map(UInt8.init)))
        do { _ = try CameraSink.copyBGRA(sample!, width: 4, height: 2); fatalError("wrong geometry accepted") }
        catch CameraError.invalidFrame {}
        var argb: CVPixelBuffer?
        precondition(CVPixelBufferCreate(kCFAllocatorDefault, 3, 2, kCVPixelFormatType_32ARGB, attributes, &argb) == kCVReturnSuccess)
        var argbFormat: CMVideoFormatDescription?
        precondition(CMVideoFormatDescriptionCreateForImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: argb!,
            formatDescriptionOut: &argbFormat) == noErr)
        var argbSample: CMSampleBuffer?
        precondition(CMSampleBufferCreateReadyWithImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: argb!,
            formatDescription: argbFormat!, sampleTiming: &timing, sampleBufferOut: &argbSample) == noErr)
        do { _ = try CameraSink.copyBGRA(argbSample!, width: 3, height: 2); fatalError("ARGB accepted as BGRA") }
        catch CameraError.invalidFrame {}
        CMSampleBufferInvalidate(sample!)
        do { _ = try CameraSink.copyBGRA(sample!, width: 3, height: 2); fatalError("invalid sample accepted") }
        catch CameraError.invalidFrame {}

        // Reject planar buffers masquerading as 32BGRA so CVPixelBufferGetBaseAddress
        // never reads PlanarComponentInfo out of bounds.
        var planarPlane0 = [UInt8](repeating: 0x11, count: 24)
        var planarPlane1 = [UInt8](repeating: 0x22, count: 24)
        try planarPlane0.withUnsafeMutableBytes { p0 in
            try planarPlane1.withUnsafeMutableBytes { p1 in
                var widths: [Int] = [3, 3]
                var heights: [Int] = [2, 2]
                var rowBytes: [Int] = [12, 12]
                var bases: [UnsafeMutableRawPointer?] = [p0.baseAddress, p1.baseAddress]
                var planar: CVPixelBuffer?
                let planarStatus = CVPixelBufferCreateWithPlanarBytes(
                    kCFAllocatorDefault, 3, 2, kCVPixelFormatType_32BGRA,
                    nil, 0, 2, &bases, &widths, &heights, &rowBytes, nil, nil, nil, &planar
                )
                if planarStatus == kCVReturnSuccess, let planar {
                    var planarFmt: CMVideoFormatDescription?
                    if CMVideoFormatDescriptionCreateForImageBuffer(
                        allocator: kCFAllocatorDefault, imageBuffer: planar, formatDescriptionOut: &planarFmt
                    ) == noErr, let planarFmt {
                        var planarSample: CMSampleBuffer?
                        if CMSampleBufferCreateReadyWithImageBuffer(
                            allocator: kCFAllocatorDefault, imageBuffer: planar,
                            formatDescription: planarFmt, sampleTiming: &timing, sampleBufferOut: &planarSample
                        ) == noErr, let planarSample {
                            do {
                                _ = try CameraSink.copyBGRA(planarSample, width: 3, height: 2)
                                fatalError("planar 32BGRA pixel buffer accepted")
                            } catch CameraError.invalidFrame {}
                        }
                    }
                }
            }
        }

        // Verify signature policy requires exact host identifier and valid same-team ID.
        precondition(CameraSink.isAuthorizedSignature(
            clientIdentifier: "org.fvid.camera", clientTeam: "TEAM123456", extensionTeam: "TEAM123456"))
        precondition(!CameraSink.isAuthorizedSignature(
            clientIdentifier: "org.other.app", clientTeam: "TEAM123456", extensionTeam: "TEAM123456"))
        precondition(!CameraSink.isAuthorizedSignature(
            clientIdentifier: "org.fvid.camera", clientTeam: "OTHERTEAM1", extensionTeam: "TEAM123456"))
        precondition(!CameraSink.isAuthorizedSignature(
            clientIdentifier: "org.fvid.camera", clientTeam: nil, extensionTeam: "TEAM123456"))
        precondition(!CameraSink.isAuthorizedSignature(
            clientIdentifier: "org.fvid.camera", clientTeam: "", extensionTeam: ""))

        print("Camera sink: padded BGRA rows, planar rejection, signature policy, geometry, format and invalid sample checks passed")
    }
}
