#!/bin/bash
# What programs for Linux ask of the desktop: `seat -f alice /bin/desktop /bin/portal_check`.
# At `portal: click`, somebody has to click on the page and choose the last file.
# This connection is only for one program.
unset WAYLAND_SOCKET
cd

name=org.freedesktop.portal
ask() {
  linux run gdbus call --session --dest $name.Desktop --object-path /org/freedesktop/portal/desktop \
    --method $name."$@" 2>&1
}
until_there() {
  for _ in {1..60}; do
    "$@" > /dev/null && return
    sleep 0.5
  done
}

echo "portal: dark: $(ask Settings.ReadOne org.freedesktop.appearance color-scheme)"
echo "portal: version: $(linux run gdbus call --session --dest $name.Desktop \
  --object-path /org/freedesktop/portal/desktop \
  --method org.freedesktop.DBus.Properties.Get $name.FileChooser version)"
echo "portal: refused: $(ask OpenURI.OpenURI '' file:///etc/passwd {} | grep -o NotAllowed)"
echo "portal: unknown: $(ask Camera.AccessCamera {} | grep -o UnknownMethod)"
echo "portal: message: $(linux run gdbus call --session --dest org.freedesktop.Notifications \
  --object-path /org/freedesktop/Notifications --method org.freedesktop.Notifications.Notify \
  test 0 '' Title '<b>text</b>' [] {} 1000)"
# A program that ends takes its window with it.
ask FileChooser.OpenFile '' Which {} | grep -c request/ | sed 's/^/portal: asked: /'
sleep 1
echo "portal: left: $(pgrep -cf 'files.--choose')"

# Firefox reads a file that it cannot see otherwise, and saves what is in it.
echo 'in the file' > z.txt
echo "portal: hidden: $(linux run cat ~/z.txt 2>&1 | grep -c 'No such file')"
cp /usr/share/testdata/choose-file.html Downloads
xdg-open Downloads/choose-file.html > /dev/null 2>&1
until_there test -s Downloads/ready.txt
sleep 1
echo "portal: click"
until_there test -s Downloads/got.txt
echo "portal: got: $(cat Downloads/got.txt)"
