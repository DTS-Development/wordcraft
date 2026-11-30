#!/usr/bin/env bash
# PPM 포크 웹 빌드: 한글 글꼴과 일본어 글꼴(OFL-1.1)을 넣어 dist/web 을 만든다.
# 한글 글꼴 세트(NanumGothic·NanumMyeongjo·NanumGothicCoding·Black Han Sans·Pretendard), 일본어 글꼴(BIZ UDPGothic Regular)과 Office 호환 글꼴(Carlito, Caladea, Liberation)만 들어간다(업스트림 릴리스에 있던 다른 글꼴은 빠진다).
# CRAFT_FONTS_EMBED=base 를 주면 대체 글꼴(NanumGothic Regular · Bold, BIZ UDPGothic Regular)만 wasm 에 넣고 나머지 세트는 뺀다: wasm 이 수십 MB 줄어 처음 받는 시간이 짧아진다.
#   뺀 글꼴은 dist/web/fonts 에 파일로 두고, 문서가 그 글꼴을 쓸 때 앱이 받아 온 뒤 다시 조판한다(받기 전과 못 받았을 때는 대체 글꼴로 그린다).
#   무엇을 뺄지는 manifest.txt 에서 정해진다(crates/fonts/build.rs): 세트에 글꼴을 더하면 그 글꼴도 받아 오는 글꼴이 된다.
# 필요: Rust 1.95+ (기본 1.99.1), wasm32-unknown-unknown target, trunk 0.21+
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
export CRAFT_FONTS_DIR="$root/ppm/fonts-ko"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.1}"
app=wordcraft-web
cd "$root/apps/$app"
# ppm-host: PPM 전용 빌드는 항상 호스트 모드(부모 PPM 창 없이는 문서를 열지 않음). 컴파일 시점 값.
# 인자 없음: release(LTO). --fast: 확인용 빠른 빌드(web-fast, 최적화는 낮음).
stamp="$(mktemp)"
trap 'rm -f "$stamp"' EXIT
case "${1:-}" in
  "") trunk build --release --features ppm-host ;;
  --fast) trunk build --cargo-profile web-fast --features ppm-host ;;
  *) echo "usage: $0 [--fast]" >&2; exit 2 ;;
esac
# ppm-host가 실제로 켜졌는지: 이번 빌드의 wasm에 ppm-host 전용 표식 문자열(launch::HOST_MARKER)이 없으면 실패한다(feature가 빠지면 잠금이 소리 없이 꺼진다).
host_wasm=0
built_wasm=""
while IFS= read -r wasm; do
  if grep -aq "wordcraft-ppm-host-build" "$wasm"; then host_wasm=1; built_wasm="$wasm"; fi
done < <(find "$root/dist/web" -name '*_bg.wasm' -newer "$stamp")
if [ "$host_wasm" != 1 ]; then
  echo "error: 이번 빌드의 wasm에 ppm-host 표식이 없다(feature가 적용되지 않음)" >&2
  exit 1
fi
# OFL-1.1 §2: the license travels with the embedded font.
mkdir -p "$root/dist/web/licenses"
cp "$root/ppm/fonts-ko/fonts/nanum-gothic/OFL.txt" "$root/dist/web/licenses/NanumGothic-OFL.txt"
# 한글 기본 글꼴 세트(나눔 명조·고딕코딩, Black Han Sans, Pretendard): 글꼴마다 자기 라이선스(Pretendard는 LICENSE)가 함께 간다.
for dir in nanum-myeongjo nanum-gothic-coding black-han-sans pretendard; do
  for lic in "$root/ppm/fonts-ko/fonts/$dir/OFL.txt" "$root/ppm/fonts-ko/fonts/$dir/LICENSE"; do
    [ -f "$lic" ] && cp "$lic" "$root/dist/web/licenses/$dir-$(basename "$lic")"
  done
done
# 일본어 글꼴(BIZ UDPGothic Regular): ?lang=ja 화면과 문서의 일본어 글자에 쓴다.
cp "$root/ppm/fonts-ko/fonts/biz-udpgothic/OFL.txt" "$root/dist/web/licenses/biz-udpgothic-OFL.txt"
# Office 호환 글꼴(Carlito, Caladea, Liberation): 글꼴마다 자기 라이선스(Caladea만 Apache-2.0)가 함께 간다.
for dir in carlito caladea liberation-sans liberation-serif liberation-mono; do
  for lic in "$root/ppm/fonts-ko/fonts/$dir/OFL.txt" "$root/ppm/fonts-ko/fonts/$dir/LICENSE.txt"; do
    [ -f "$lic" ] && cp "$lic" "$root/dist/web/licenses/$dir-$(basename "$lic")"
  done
done
# CRAFT_FONTS_EMBED=base: wasm 에서 뺀 글꼴을 앱 옆(dist/web/fonts)에 둔다. 앱은 manifest 의 경로 그대로(fonts/<폴더>/<파일>) 받아 온다.
# 뺀 글꼴의 경로는 wasm 에 글자로 들어 있으므로(LAZY_FONTS), manifest 의 파일 가운데 wasm 이 이름을 아는 것만 옮긴다: 빌드와 파일이 어긋나지 않는다.
rm -rf "$root/dist/web/fonts"
if [ "${CRAFT_FONTS_EMBED:-}" = base ]; then
  lazy_fonts=0
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    if grep -aqF "$file" "$built_wasm"; then
      mkdir -p "$root/dist/web/$(dirname "$file")"
      cp "$root/ppm/fonts-ko/$file" "$root/dist/web/$file"
      lazy_fonts=$((lazy_fonts + 1))
    fi
  done < <(grep -v '^[[:space:]]*#' "$root/ppm/fonts-ko/fonts/manifest.txt" | awk -F' [|] ' 'NF >= 3 { print $3 }')
  if [ "$lazy_fonts" = 0 ]; then
    echo "error: CRAFT_FONTS_EMBED=base 인데 wasm 에 받아 올 글꼴 목록이 없다(글꼴 세트가 그대로 들어갔다)" >&2
    exit 1
  fi
  echo "fonts: wasm 에서 뺀 글꼴 $lazy_fonts 개를 dist/web/fonts 에 두었다"
fi
# 관리자 화면이 읽는 명령 목록(공통 형식: app, schema, 명령마다 id, label, labelKo, location 배열, grades.builder).
# 잠금 표에서 만들어 표와 어긋나지 않는다. 임시 파일에 쓰고 성공했을 때만 옮겨서, 실패해도 빈 파일이 남지 않는다.
cd "$root"
tmp_cmds="$(mktemp)"
trap 'rm -f "$stamp" "$tmp_cmds"' EXIT
cargo run -q -p wordcraft-ui-egui --example commands_json > "$tmp_cmds"
chmod 644 "$tmp_cmds"
mv "$tmp_cmds" "$root/dist/web/commands.json"
