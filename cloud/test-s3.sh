#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "$0")"
container=$(docker run --rm -d -p 127.0.0.1::9000 \
    -e MINIO_ROOT_USER=gallytest -e MINIO_ROOT_PASSWORD=gallytest-secret \
    --entrypoint /opt/bitnami/minio/bin/minio \
    bitnamilegacy/minio@sha256:50cec18ac4184af4671a78aedd5554942c8ae105d51a465fa82037949046da01 \
    server /tmp/gally-s3)
trap 'docker stop --time 2 "$container" >/dev/null' EXIT
export GALLY_S3_TEST_ENDPOINT="http://$(docker port "$container" 9000/tcp)"

for ((attempt = 0; attempt < 30; attempt++)); do
    if curl --fail --silent --max-time 1 --output /dev/null "$GALLY_S3_TEST_ENDPOINT/minio/health/ready"; then
        cargo test --manifest-path s3/Cargo.toml --test multipart -- --ignored "$@"
        exit
    fi
    sleep 1
done
docker logs "$container" >&2
exit 1
