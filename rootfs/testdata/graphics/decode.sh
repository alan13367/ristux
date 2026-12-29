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

# What films in H.264 can consist of, for the decoder of Ristux: it has to find the same pictures
kind() { # FILE SIZE OPTIONS...
    file=$1; size=$2; shift 2
    ffmpeg $quiet -f lavfi -i "testsrc2=s=$size:r=30:d=2,noise=alls=12:allf=t" -pix_fmt yuv420p \
        -c:v libx264 "$@" "$file"
    ffmpeg $quiet -i "$file" -pix_fmt yuv420p -f rawvideo - | md5sum > "$file.sum"
}
kind own-baseline.mp4 854x480 -profile:v baseline
kind own-main.mkv 1280x720 -profile:v main -bf 3
kind own-slices.mp4 1920x1080 -preset veryfast -x264-params slices=7:keyint=20:ref=4
kind own-rounding.mp4 640x360 -x264-params cqm=jvt:b-pyramid=strict:bframes=5:ref=8
kind own-temporal.mp4 640x360 -x264-params direct=temporal:weightb=1:bframes=4:b-adapt=0:ref=6
kind own-open.mkv 322x242 -x264-params open-gop=1:keyint=12:bframes=3:weightp=2:ref=16
kind own-inside.mp4 176x144 -x264-params keyint=1:constrained-intra=1:no-deblock=1
kind own-uhd.mp4 3840x2160 -preset ultrafast -bf 2 -b:v 40M
