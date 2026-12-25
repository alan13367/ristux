#!/bin/sh
export HOME=/root
export PATH=/bin

printf '[pack]\n\tthreads = 1\n' >/root/.gitconfig || exit 1

cargo --version || exit 1

mkdir /tmp/cargo-git-dependency || exit 1
cd /tmp/cargo-git-dependency
gzip -dc /usr/share/testdata/cargo-git-dependency.tar.gz | tar -xf - || exit 1
cp -r /usr/share/testdata/cargo-git-consumer /tmp/cargo-git-consumer || exit 1
cd /tmp/cargo-git-consumer
cargo metadata --format-version 1 || exit 1
echo cargo-local-git-ok

mkdir -p /root/.ssh || exit 1
cp /usr/share/testdata/ssh-smoke-id_ed25519 /root/.ssh/id_ed25519 || exit 1
chmod 600 /root/.ssh/id_ed25519 || exit 1
printf "[10.0.2.2]:$2 " >/root/.ssh/known_hosts || exit 1
cat /usr/share/testdata/ssh-smoke-id_ed25519.pub >>/root/.ssh/known_hosts || exit 1
cp -r /usr/share/testdata/cargo-git-consumer /tmp/cargo-ssh-git-consumer || exit 1
sed "s#file:///tmp/cargo-git-dependency#ssh://$1@10.0.2.2:$2/tmp/ristux-ssh-repo#" /tmp/cargo-ssh-git-consumer/Cargo.toml >/tmp/cargo-ssh-git-consumer/Cargo.toml.new || exit 1
mv /tmp/cargo-ssh-git-consumer/Cargo.toml.new /tmp/cargo-ssh-git-consumer/Cargo.toml || exit 1
cd /tmp/cargo-ssh-git-consumer
GIT_SSH_VARIANT=ssh cargo metadata --format-version 1 || exit 1
echo cargo-ssh-git-ok

echo toolchain-smoke: done
