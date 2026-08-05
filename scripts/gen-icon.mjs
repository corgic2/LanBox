// 生成 LanBox 应用图标（纯 Node 实现，无图像工具依赖）：
// - src-tauri/icons/32x32.png（PNG，手写编码）
// - src-tauri/icons/icon.ico（PNG-in-ICO 封装，Vista+ 支持）
//
// 用法：node scripts/gen-icon.mjs
// 想换图标：修改下方像素绘制逻辑后重跑，或直接替换 src-tauri/icons/ 下的文件。

import { deflateSync } from "node:zlib";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const SIZE = 32;
const root = join(dirname(fileURLToPath(import.meta.url)), "..");
// Tauri 约定：图标位于 src-tauri/icons/（tauri-build 按此路径查找）
const iconsDir = join(root, "src-tauri", "icons");

// ---- 像素绘制 ----
// 深色背景 + 中央亮蓝「盒子」边框（呼应 LanBox 定位）
const BG = [20, 22, 26]; // #14161a
const ACCENT = [79, 140, 255]; // #4f8cff

function pixel(x, y) {
  // 中央 20x20 的框（外框 2px 亮蓝，内部透出背景色）
  const inBox = x >= 6 && x <= 25 && y >= 6 && y <= 25;
  const isFrame =
    inBox &&
    (x <= 7 || x >= 24 || y <= 7 || y >= 24); // 2px 边框
  if (isFrame) return ACCENT;
  return BG;
}

// ---- PNG 编码 ----
function crc32(buf) {
  let table = crc32.table;
  if (!table) {
    table = crc32.table = new Int32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      table[n] = c;
    }
  }
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = table[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const typeBuf = Buffer.from(type, "ascii");
  const crcBuf = Buffer.alloc(4);
  crcBuf.writeUInt32BE(crc32(Buffer.concat([typeBuf, data])));
  return Buffer.concat([len, typeBuf, data, crcBuf]);
}

function encodePng(size) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0); // width
  ihdr.writeUInt32BE(size, 4); // height
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // color type: RGBA
  // 每行前加 filter byte 0，行内为 RGBA 像素
  const raw = Buffer.alloc(size * (1 + size * 4));
  for (let y = 0; y < size; y++) {
    const rowStart = y * (1 + size * 4);
    raw[rowStart] = 0;
    for (let x = 0; x < size; x++) {
      const [r, g, b] = pixel(x, y);
      const o = rowStart + 1 + x * 4;
      raw[o] = r;
      raw[o + 1] = g;
      raw[o + 2] = b;
      raw[o + 3] = 255;
    }
  }
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

// ---- ICO 封装（单图像 PNG-in-ICO）----
function encodeIco(png) {
  const header = Buffer.alloc(6);
  header.writeUInt16LE(0, 0); // reserved
  header.writeUInt16LE(1, 2); // type: icon
  header.writeUInt16LE(1, 4); // count
  const entry = Buffer.alloc(16);
  entry[0] = SIZE === 256 ? 0 : SIZE; // width
  entry[1] = SIZE === 256 ? 0 : SIZE; // height
  entry[2] = 0; // color count
  entry[3] = 0; // reserved
  entry.writeUInt16LE(1, 4); // planes
  entry.writeUInt16LE(32, 6); // bit count
  entry.writeUInt32LE(png.length, 8); // bytes in resource
  entry.writeUInt32LE(6 + 16, 12); // image offset
  return Buffer.concat([header, entry, png]);
}

mkdirSync(iconsDir, { recursive: true });
const png = encodePng(SIZE);
writeFileSync(join(iconsDir, "32x32.png"), png);
writeFileSync(join(iconsDir, "icon.ico"), encodeIco(png));
console.log(`已生成 icons/icon.ico (${png.length + 22} bytes) 与 icons/32x32.png`);
