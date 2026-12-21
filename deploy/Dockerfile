# The server's image, from binaries already built (see .github/workflows):
# the build context holds amd64/tide-server and arm64/tide-server.
FROM --platform=$BUILDPLATFORM alpine:3 AS dirs
RUN mkdir /data

FROM alpine:3
ARG TARGETARCH
RUN apk add --no-cache su-exec
COPY --chmod=755 ${TARGETARCH}/tide-server /usr/local/bin/tide-server
COPY --from=dirs --chown=10001:10001 /data /data
RUN printf '%s\n' \
  '#!/bin/sh' \
  'set -eu' \
  'if [ "$(id -u)" = "0" ]; then' \
  '    PUID="${PUID:-10001}"' \
  '    PGID="${PGID:-10001}"' \
  '    DATA="${TIDE_DATA:-/data}"' \
  '    mkdir -p "$DATA"' \
  '    if [ "$(stat -c "%u:%g" "$DATA" 2>/dev/null || echo "")" != "$PUID:$PGID" ]; then' \
  '        chown -R "$PUID:$PGID" "$DATA"' \
  '    fi' \
  '    exec su-exec "$PUID:$PGID" "$@"' \
  'fi' \
  'exec "$@"' \
  > /usr/local/bin/entrypoint.sh && chmod 755 /usr/local/bin/entrypoint.sh
WORKDIR /data
VOLUME /data
ENV TIDE_DATA=/data TIDE_TOKEN_FILE=/data/token TIDE_LISTEN=0.0.0.0:18130 PUID=10001 PGID=10001
EXPOSE 18130
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD wget -qO /dev/null http://127.0.0.1:18130/ || exit 1
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
CMD ["tide-server"]
