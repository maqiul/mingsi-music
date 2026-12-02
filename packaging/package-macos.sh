#!/usr/bin/env bash
# 把 target/release 的两个产物装成一个 .app,再压成 dmg。
# 与 packaging/package-windows.ps1 同一套内容物:宿主 + 内置音源插件 + 许可文档。
#
#   bash packaging/package-macos.sh        # 需要 macOS 自带的 hdiutil 与 codesign
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
rel="$root/target/release"
dist="$root/dist"

ver="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$root/Cargo.toml" | head -n1)"
if [ -z "$ver" ]; then
  echo "cannot read workspace version from Cargo.toml" >&2
  exit 1
fi
arch="$(uname -m)"
case "$arch" in
  arm64) slug="macos-arm64" ;;
  x86_64) slug="macos-x64" ;;
  *) slug="macos-$arch" ;;
esac
out="$dist/mingsi-music-$ver-$slug.dmg"

for f in "$rel/mingsi-app" "$rel/mingsi-source-huawei"; do
  if [ ! -f "$f" ]; then
    echo "missing release binary: $f (run cargo build --release --workspace first)" >&2
    exit 1
  fi
done

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
# 挂载点的根目录必须装着 .app 本身:hdiutil 的 -srcfolder 给的是某个文件夹时,
# 挂载出来的根摊开的是它的「内容」而不是它自己,直接指 .app 会让人 Mount 完
# 只看见 Contents/。所以先铺一个 dmg 根,把应用包放进去,再补一个指向本机「应用程序」
# 的软链,让拖拽安装这一步在窗口里就能完成。
dmgroot="$stage/dmg"
mkdir -p "$dmgroot"
app="$dmgroot/mingsi-music.app"
macos="$app/Contents/MacOS"
res="$app/Contents/Resources"
plugin="$res/plugins/huawei"
mkdir -p "$macos" "$plugin/bin" "$res/docs"
ln -s /Applications "$dmgroot/Applications"

install -m 0755 "$rel/mingsi-app" "$macos/mingsi-app"
install -m 0755 "$rel/mingsi-source-huawei" "$plugin/bin/mingsi-source-huawei"
install -m 0644 "$root/crates/mingsi-source-huawei/source.json" "$plugin/source.json"
install -m 0644 "$root/LICENSE" "$res/LICENSE"
install -m 0644 "$root/NOTICE" "$res/NOTICE"
install -m 0644 "$root/docs/DISCLAIMER.md" "$res/docs/DISCLAIMER.md"
install -m 0644 "$root/docs/icons.LICENSE.txt" "$res/docs/icons.LICENSE.txt"

# 图标:把 build.rs 落在 OUT_DIR 的各档 PNG 拼成 iconset,再由 iconutil 打成 .icns。
# iconutil 认的是文件名而不是图片尺寸,所以按苹果那张命名表把现成的档拷过去。
icon_dir="$(ls -d "$rel"/build/mingsi-app-*/out 2>/dev/null | head -n1 || true)"
if [ -n "$icon_dir" ]; then
  iconset="$stage/mingsi.iconset"
  mkdir -p "$iconset"
  for pair in \
    "16x16:16" "16x16@2x:32" "32x32:32" "32x32@2x:64" \
    "128x128:128" "128x128@2x:256" "256x256:256" "256x256@2x:512" \
    "512x512:512" "512x512@2x:1024"; do
    name="${pair%%:*}"
    size="${pair##*:}"
    if [ -f "$icon_dir/mingsi-$size.png" ]; then
      cp "$icon_dir/mingsi-$size.png" "$iconset/icon_$name.png"
    fi
  done
  iconutil -c icns "$iconset" -o "$res/mingsi-music.icns" || echo "warning: iconutil failed" >&2
  rm -rf "$iconset"
else
  echo "warning: no icon png found under $rel/build/mingsi-app-*/out" >&2
fi

# 插件放在 Contents/Resources 而不是 MacOS 里,靠宿主那条「可执行文件在 MacOS
# 目录时就顺手找同级 Resources/plugins」的候选规则接上,见 crates/mingsi-app/src/plugins.rs。
cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>mingsi-music</string>
	<key>CFBundleDisplayName</key><string>明思音乐</string>
	<key>CFBundleIdentifier</key><string>dev.maqiu.mingsi-music</string>
	<key>CFBundleExecutable</key><string>mingsi-app</string>
	<key>CFBundleIconFile</key><string>mingsi-music</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$ver</string>
	<key>CFBundleVersion</key><string>$ver</string>
	<key>LSMinimumSystemVersion</key><string>11.0</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSHumanReadableCopyright</key><string>AGPL-3.0-only,见 LICENSE 与 NOTICE</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.music</string>
</dict>
</plist>
PLIST

# 没有开发者证书,只能做 ad-hoc 签名:苹果芯片上未签名的二进制根本跑不起来,
# 而这道签名不改变「下载后需在隐私与安全性里放行」这个事实。失败不拦打包。
codesign --force --deep --sign - "$app" 2>/dev/null || true

mkdir -p "$dist"
rm -f "$out"
hdiutil create -quiet -volname "mingsi-music $ver" -srcfolder "$dmgroot" -ov -format UDZO "$out"
echo "dmg=$out"
