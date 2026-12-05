# Bake the MinIO bootstrap script and policies into an image so a Coolify
# Docker Compose application does not depend on host bind mounts from a Git
# checkout. The mc base is the same digest-pinned fork used by the stack.
FROM pgsty/mc:RELEASE.2026-11-12T00-00-00Z@sha256:b532278b7a3747dbab6fe45eebb40a653efa704e6758e24e9d9ec54fc96c1800

COPY docker/minio-init.sh /init/minio-init.sh
COPY docker/minio-policies /policies

ENTRYPOINT ["/bin/sh", "/init/minio-init.sh"]
