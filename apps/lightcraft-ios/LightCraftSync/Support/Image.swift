// Turning the engine's pixels into images, and the few strings the screens show.

import UIKit

extension RenderedImage {
    /// The engine's display sRGB bytes (R, G, B, A, row by row) as a UIImage.
    var uiImage: UIImage? {
        let width = Int(self.width)
        let height = Int(self.height)
        guard width > 0, height > 0, rgba.count >= width * height * 4 else { return nil }
        guard let provider = CGDataProvider(data: rgba as CFData) else { return nil }
        // the engine's layout: 4 bytes a pixel in R, G, B, A order, alpha last, straight (not
        // premultiplied): kCGBitmapByteOrder32Big + kCGImageAlphaLast is exactly that
        let info = CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue).union(.byteOrder32Big)
        guard let image = CGImage(
            width: width,
            height: height,
            bitsPerComponent: 8,
            bitsPerPixel: 32,
            bytesPerRow: width * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: info,
            provider: provider,
            decode: nil,
            shouldInterpolate: true,
            intent: .defaultIntent
        ) else { return nil }
        return UIImage(cgImage: image)
    }
}

/// "340 MB" / "1.2 GB", as the Sync page writes sizes.
func byteText(_ bytes: UInt64) -> String {
    if bytes >= 1 << 30 {
        let gb = Double(bytes) / Double(1 << 30)
        return gb >= 9.95 ? String(format: "%.0f GB", gb) : String(format: "%.1f GB", gb)
    }
    return "\(max(bytes / (1 << 20), 1)) MB"
}

/// The day of an ISO 8601 capture or import time, for the grid's subtitle.
func dayText(_ iso: String?) -> String {
    guard let iso, iso.count >= 10 else { return "" }
    return String(iso.prefix(10))
}
