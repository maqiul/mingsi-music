#!/usr/bin/env bash
# 把 target/release 的两个产物铺成 Debian 目录树并打出 .deb。
# 与 packaging/package-windows.ps1 同一套内容物:宿主 + 内置音源插件 + 许可文档。
#
#   bash packaging/package-linux.sh        # 需要 dpkg-deb(Debian/Ubuntu 自带)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
rel="$root/target/release"
dist="$root/dist"

# 版本号只从 workspace 清单读,免得打包脚本和代码各说各话。
ver="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$root/Cargo.toml" | head -n1)"
if [ -z "$ver" ]; then
  echo "cannot read workspace version from Cargo.toml" >&2
  exit 1
fi
arch="$(dpkg --print-architecture)"
pkg_name="mingsi-music_${ver}_$arch"
out="$dist/$pkg_name.deb"

for f in "$rel/mingsi-app" "$rel/mingsi-source-huawei"; do
  if [ ! -f "$f" ]; then
    echo "missing release binary: $f (run cargo build --release --workspace first)" >&2
    exit 1
  fi
done

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
tree="$stage/pkg"
app="$tree/opt/mingsi-music"
plugin="$app/plugins/huawei"
mkdir -p "$tree/DEBIAN" "$tree/usr/bin" "$tree/usr/share/applications" \
  "$plugin/bin" "$app/docs"

install -m 0755 "$rel/mingsi-app" "$app/mingsi-app"
install -m 0755 "$rel/mingsi-source-huawei" "$plugin/bin/mingsi-source-huawei"
install -m 0644 "$root/crates/mingsi-source-huawei/source.json" "$plugin/source.json"
install -m 0644 "$root/LICENSE" "$app/LICENSE"
install -m 0644 "$root/NOTICE" "$app/NOTICE"
install -m 0644 "$root/docs/DISCLAIMER.md" "$app/docs/DISCLAIMER.md"
install -m 0644 "$root/docs/icons.LICENSE.txt" "$app/docs/icons.LICENSE.txt"

# 图标:build.rs 已经把各档 PNG 落进它的 OUT_DIR,这里按 hicolor 目录规范摆好。
# 找不到就退到「没有图标」:桌面项拿通用图标照样能起,不该因此断掉整个打包。
icon_dir="$(ls -d "$rel"/build/mingsi-app-*/out 2>/dev/null | head -n1 || true)"
if [ -n "$icon_dir" ]; then
  for size in 16 32 48 64 128 256 512; do
    src="$icon_dir/mingsi-$size.png"
    if [ -f "$src" ]; then
      dest="$tree/usr/share/icons/hicolor/${size}x${size}/apps"
      mkdir -p "$dest"
      install -m 0644 "$src" "$dest/mingsi-music.png"
    fi
  done
else
  echo "warning: no icon png found under $rel/build/mingsi-app-*/out" >&2
fi

# 桌面入口:装到系统菜单里,Exec 指绝对路径,不依赖 PATH。
cat >"$tree/usr/share/applications/mingsi-music.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Version=1.0
Name=mingsi-music
Name[zh_CN]=明思音乐
GenericName=Music Player
GenericName[zh_CN]=音乐播放器
Comment=Online music player with pluggable sources
Comment[zh_CN]=可插拔音源的在线音乐播放器
Exec=/opt/mingsi-music/mingsi-app
Icon=mingsi-music
Terminal=false
Categories=AudioVideo;Audio;Player;
Keywords=music;player;在线音乐;音乐播放器;
StartupWMClass=mingsi-app
DESKTOP

# 命令行走软链:卸载时由 dpkg 一并删掉,不留残余。
ln -s /opt/mingsi-music/mingsi-app "$tree/usr/bin/mingsi-music"

size="$(du -xs --exclude=DEBIAN -k "$tree" | cut -f1)"
cat >"$tree/DEBIAN/control" <<CONTROL
Package: mingsi-music
Version: $ver
Architecture: $arch
Maintainer: maqiu <maqiul@users.noreply.github.com>
Homepage: https://github.com/maqiul/mingsi-music
Installed-Size: $size
Section: sound
Priority: optional
Description: Online music player with pluggable sources
  明思音乐:一个桌面音乐播放器,音源以独立进程插件的形式挂载,
  仓库内置华为音乐音源。数据落在 \$XDG_DATA_HOME/mingsi-music。
 .
 播放需要本机装有可用的浏览器内核与音频栈,详见仓库内 docs/DISCLAIMER.md。
CONTROL

mkdir -p "$dist"
rm -f "$out"
dpkg-deb --root-owner-group -Zxz -b "$tree" "$out" >/dev/null
echo "deb=$out"
