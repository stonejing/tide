# The server's image, from binaries already built (see .github/workflows):
# the build context holds amd64/tide-server and arm64/tide-server.
FROM --platform=$BUILDPLATFORM alpine:3 AS dirs
RUN mkdir /data

FROM alpine:3
ARG TARGETARCH
COPY --chmod=755 ${TARGETARCH}/tide-server /usr/local/bin/tide-server
COPY --from=dirs --chown=10001:10001 /data /data
USER 10001:10001
WORKDIR /data
VOLUME /data
ENV TIDE_DATA=/data TIDE_TOKEN_FILE=/data/token TIDE_LISTEN=0.0.0.0:18130
EXPOSE 18130
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD wget -qO /dev/null http://127.0.0.1:18130/ || exit 1
CMD ["tide-server"]
