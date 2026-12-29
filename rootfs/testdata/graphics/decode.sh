# Decodes films with the CPU and with the GPU, inside of the other system, and compares all pictures.
# Usage: decode.sh DIRECTORY
cd "$1" || exit 1
quiet="-hide_banner -loglevel error -y"
one() { # FILE OPTIONS FOR THE FORMAT...
    file=$1; shift
    ffmpeg $quiet -f lavfi -i testsrc2=s=1920x1080:r=60:d=5 -f lavfi -i sine=440:d=5 -pix_fmt yuv420p \
        "$@" -b:v 10M "$file" > /dev/null 2>&1
    ffmpeg $quiet -i "$file" -an -frames:v 120 -f framemd5 cpu
    ffmpeg $quiet -hwaccel vaapi -hwaccel_output_format vaapi -i "$file" -an -frames:v 120 \
        -vf hwdownload,format=nv12,format=yuv420p -f framemd5 gpu
    grep -v '^#' cpu > cpu.list; grep -v '^#' gpu > gpu.list
    if [ "$(wc -l < cpu.list)" = 120 ] && cmp -s cpu.list gpu.list; then echo "$file: the same"; else
        echo "$file: $(diff cpu.list gpu.list | grep -c '^>') of $(wc -l < gpu.list) differ"; fi
}
one h264.mp4 -c:v libx264 -preset veryfast -c:a aac
one hevc.mp4 -c:v libx265 -preset ultrafast -c:a aac
one vp9.webm -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -row-mt 1 -c:a libopus
one av1.mp4 -c:v libsvtav1 -preset 12 -c:a aac
