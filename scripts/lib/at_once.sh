# How many virtual machines can run at the same time, for scripts that start several.

# Prints how many, for machines with so many GiB of memory. Each has four CPUs, which QEMU emulates.
# Most of them wait most of the time, but with more at once, checks that measure time notice.
at_once() {
  local cores bytes count fitting
  cores=$(getconf _NPROCESSORS_ONLN)
  bytes=$(sysctl -n hw.memsize 2>/dev/null) ||
    bytes=$(($(getconf _PHYS_PAGES) * $(getconf PAGESIZE)))
  count=$((cores / 2))
  # At most half of the memory.
  fitting=$((bytes / 1024 / 1024 / 1024 / 2 / $1))
  (( count <= fitting )) || count=$fitting
  echo $((count > 0 ? count : 1))
}
