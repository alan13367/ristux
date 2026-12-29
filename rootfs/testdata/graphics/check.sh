#!/bin/bash
# Checks programs that use the GPU: Vulkan and OpenGL in windows, videos, `player`, and Firefox with
# WebGL and videos. It needs a computer with such a GPU, the network, Firefox, and a user, and installs Mesa,
# Intel's driver for videos, and FFmpeg.
#
# Usage: sudo graphics_check USER
passed=0 failed=0
right() { # NAME COMMAND...
    if "${@:2}" > /dev/null 2>&1; then passed=$((passed + 1)); else
        failed=$((failed + 1)); echo "FAILED: $1"; fi
}
[ -c /dev/dri/renderD128 ] || { echo "graphics: there is no GPU for programs."; exit 1; }
user=${1:?usage: graphics_check USER}
here=/usr/share/testdata/graphics
work=$(mktemp -d); chmod 777 "$work"
films=$(mktemp -d -p ~)

# Lets something run in a desktop of its own, for as many seconds at most.
show() { # SECONDS COMMAND...
    timeout -k 1 "$1" seat -f "$user" /bin/desktop /bin/linux run "${@:2}" > "$work/out" 2>&1
}

linux search mesa-egl > /dev/null
linux install mesa-dri-gallium mesa-egl mesa-gles mesa-gbm mesa-vulkan-intel vulkan-loader \
    mesa-demos vkmark intel-media-driver ffmpeg > "$work/install" 2>&1
right "Mesa and the driver for videos are there" [ $? = 0 ]

# With and without vertical blank. A picture that is forgotten ends in a program that never does.
for way in fifo mailbox; do
    show 20 vkmark --winsys wayland -p $way -s 1280x720 -b vertex:duration=2 -b cube:duration=2
    right "Vulkan ends, $way" [ $? = 0 ]
    speed=$(sed -n 's/.*FPS: \([0-9]*\) .*/\1/p' "$work/out" | sort -n | head -n 1)
    case $way in
        fifo) right "Vulkan with vertical blank: $speed" [ "${speed:-0}" -ge 55 -a "${speed:-0}" -le 61 ] ;;
        mailbox) right "Vulkan without: $speed" [ "${speed:-0}" -ge 300 ] ;;
    esac
done
show 20 eglinfo -B
right "OpenGL uses the GPU" grep -q "OpenGL.*renderer.*Intel" "$work/out"

cp "$here/decode.sh" "$films"
(cd "$films" && linux run sh decode.sh "$films") > "$work/films" 2>&1
for film in h264.mp4 hevc.mp4 vp9.webm av1.mp4; do
    right "the GPU decodes $film as the CPU does" grep -q "$film: the same" "$work/films"
done

for film in "$films"/own-*.m??; do
    right "Ristux decodes ${film##*/} as FFmpeg does" \
        [ "$(video_check --raw "$film" | md5sum)" = "$(cat "$film.sum")" ]
done
right "films can be damaged, and go on from anywhere" \
    video_check "$here/film.mp4" "$films/h264.mp4" "$films/own-open.mkv"

cp "$films/h264.mp4" "$work"; chmod a+r "$work/h264.mp4"
timeout 20 seat -f "$user" /bin/desktop /bin/player --report "$work/h264.mp4" > "$work/player" 2>&1
right "the player shows all pictures in time: $(grep shown "$work/player")" \
    grep -q "^\(29[7-9]\|300\) pictures shown, [0-3] left out; [0-4]\.. ms" "$work/player"

python3 "$here/server.py" "$work/said" "$films" &
server=$!
said() { grep -q "$1" "$work/said"; }
show 25 timeout 20 firefox-esr --kiosk http://127.0.0.1:8799/webgl.html
for film in h264.mp4 vp9.webm av1.mp4; do
    show 20 timeout 13 env MOZ_LOG=Dmabuf:4 firefox-esr --kiosk "http://127.0.0.1:8799/video.html?$film"
    right "Firefox plays $film: $(grep "$film" "$work/said")" \
        said "$film: \(5[89]\|6[01]\) pictures a second, 1\?[0-9] dropped"
    right "with the GPU" [ "$(grep -c "Got VA-API DMABufSurface" "$work/out")" -ge 200 ]
done
kill $server
right "WebGL uses the GPU" said "WebGL: .*Intel"
right "WebGL draws the right pixels" said "WebGL: 0 wrong pixels"
right "WebGL is smooth: $(grep second "$work/said")" said "WebGL: \(5[5-9]\|6[01]\) pictures"

[ $failed = 0 ] || cat "$work/films" "$work/said"
rm -r "$work" "$films"
echo "graphics: $passed passed, $failed failed"
[ $failed = 0 ]
