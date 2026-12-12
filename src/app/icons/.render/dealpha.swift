import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
guard args.count == 3,
      let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: args[1]) as CFURL, nil),
      let image = CGImageSourceCreateImageAtIndex(source, 0, nil) else { exit(1) }
let w = image.width
let h = image.height
guard let ctx = CGContext(
    data: nil, width: w, height: h, bitsPerComponent: 8,
    bytesPerRow: w * 4, space: CGColorSpaceCreateDeviceRGB(),
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
) else { exit(1) }
ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
guard let raw = ctx.data else { exit(1) }
let px = raw.assumingMemoryBound(to: UInt8.self)

func isWhite(_ i: Int) -> Bool {
    px[i] > 247 && px[i + 1] > 247 && px[i + 2] > 247
}

var visited = [Bool](repeating: false, count: w * h)
var queue = [Int]()
queue.reserveCapacity(w * h / 2)
func push(_ x: Int, _ y: Int) {
    if x < 0 || y < 0 || x >= w || y >= h { return }
    let idx = y * w + x
    if visited[idx] { return }
    visited[idx] = true
    if isWhite(idx * 4) { queue.append(idx) }
}
for x in 0..<w { push(x, 0); push(x, h - 1) }
for y in 0..<h { push(0, y); push(w - 1, y) }
var head = 0
while head < queue.count {
    let idx = queue[head]
    head += 1
    px[idx * 4 + 3] = 0
    let x = idx % w
    let y = idx / w
    push(x - 1, y); push(x + 1, y); push(x, y - 1); push(x, y + 1)
}
guard let out = ctx.makeImage(),
      let dest = CGImageDestinationCreateWithURL(
          URL(fileURLWithPath: args[2]) as CFURL,
          UTType.png.identifier as CFString, 1, nil
      ) else { exit(1) }
CGImageDestinationAddImage(dest, out, nil)
guard CGImageDestinationFinalize(dest) else { exit(1) }
