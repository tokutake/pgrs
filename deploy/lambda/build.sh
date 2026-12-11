#!/bin/sh
# Build the Lambda package: a static binary named "bootstrap".
#   needs: rustup target add x86_64-unknown-linux-musl; apt-get install musl-tools
set -e
cd "$(dirname "$0")/../.."
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release --features s3 --target x86_64-unknown-linux-musl --bin pgrs
mkdir -p deploy/lambda/build
cp target/x86_64-unknown-linux-musl/release/pgrs deploy/lambda/build/bootstrap
strip deploy/lambda/build/bootstrap 2>/dev/null || true
echo "deploy/lambda/build/bootstrap"
