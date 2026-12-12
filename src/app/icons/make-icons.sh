#!/usr/bin/env bash
# 从矢量源 icon.svg 派生应用图标（icon.png / icon.icns）与托盘图标（tray.png）。
#
# 依赖（均为 macOS 系统自带，无需安装）：
#   qlmanage  —— 渲染 SVG（QuickLook）
#   sips      —— 生成各尺寸位图
#   iconutil  —— 打包 macOS .icns
#
# 用法：bash make-icons.sh
# 说明：icon.svg 是唯一设计源；本脚本只覆盖派生文件，不删除任何内容。
set -euo pipefail
cd "$(dirname "$0")"

# 渲染输出放工作区内（mktemp 在部分沙箱下不可用）；.render/ 不入库
mkdir -p .render

# 去白底：qlmanage 渲染 SVG 缩略图会垫不透明白底。只清除「从画面边缘连通的白色」
# （洪水填充），保留图形内部的白色（如箭头），输出透明背景 PNG。
write_dealpha() {
  cat > .render/dealpha.swift << 'SWIFT'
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
SWIFT
}

render_svg() {
  local size="$1" out="$2"
  qlmanage -t -s "$size" -o .render icon.svg > /dev/null
  cp .render/icon.svg.png "$out"
}

write_dealpha

echo "渲染 icon.svg → icon.png（1024，去白底）"
render_svg 1024 .render/icon-raw.png
xcrun swift .render/dealpha.swift .render/icon-raw.png icon.png

echo "生成 iconset 并打包 icon.icns"
mkdir -p icon.iconset
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" icon.png --out "icon.iconset/icon_${size}x${size}.png" > /dev/null
  sips -z "$((size * 2))" "$((size * 2))" icon.png --out "icon.iconset/icon_${size}x${size}@2x.png" > /dev/null
done
iconutil -c icns icon.iconset -o icon.icns

echo "渲染托盘图标 → tray.png（剪影 + 去白底 + 透明）"
qlmanage -t -s 44 -o .render tray.svg > /dev/null
xcrun swift .render/dealpha.swift .render/tray.svg.png tray.png

echo "完成：icon.png / icon.icns / tray.png（中间产物 icon.iconset/ 不入库）"
