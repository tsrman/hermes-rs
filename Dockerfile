# syntax=docker/dockerfile:1.7

ARG RUST_VERSION=1.100.0

FROM rust:${RUST_VERSION}-bookworm AS builder

ARG HSR_FEATURES=""

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN set -eux; \
    if [ -n "${HSR_FEATURES}" ]; then \
      cargo build --release --locked -p hermes-cli --features "${HSR_FEATURES}"; \
    else \
      cargo build --release --locked -p hermes-cli; \
    fi; \
    strip /src/target/release/hsr

# The embedded variant reads audio and video (`transcribe`, `video_frames`). Debian's ffmpeg takes
# 470 MB; this one has only common formats, and no network, since users' files are not trusted.
FROM debian:trixie-slim AS media

ARG HSR_FEATURES=""
ARG FFMPEG_VERSION=7.1.6
ARG FFMPEG_SHA256=d1406dea139dba8b99409d78222272fe25fe30cc5dad7e11c70874f45e4ed17f

RUN set -eux; \
    mkdir -p /out/bin /out/lib; \
    case ",${HSR_FEATURES}," in *,embedded-python,*) ;; *) exit 0 ;; esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev libdav1d-dev make nasm pkg-config xz-utils zlib1g-dev; \
    curl -fsSL --retry 3 -o /tmp/ffmpeg.tar.xz "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz"; \
    echo "${FFMPEG_SHA256}  /tmp/ffmpeg.tar.xz" | sha256sum -c -; \
    mkdir /tmp/ffmpeg; \
    tar -xJf /tmp/ffmpeg.tar.xz -C /tmp/ffmpeg --strip-components=1; \
    cd /tmp/ffmpeg; \
    ./configure --disable-everything --disable-autodetect --disable-network --disable-doc \
      --disable-debug --disable-ffplay --disable-ffprobe --disable-avdevice \
      --enable-zlib --enable-libdav1d --extra-ldflags=-Wl,-rpath,/usr/local/lib \
      --enable-protocol=file,pipe \
      --enable-demuxer=mov,matroska,avi,asf,flv,mpegts,mpegps,mpegvideo,ogg,mp3,aac,ac3,flac,wav,amr \
      --enable-parser=h264,hevc,vp8,vp9,av1,mpeg4video,mpegvideo,mpegaudio,aac,aac_latm,ac3,opus,vorbis,flac,mjpeg,png \
      --enable-decoder=h264,hevc,vp8,vp9,libdav1d,mpeg4,msmpeg4v2,msmpeg4v3,mpeg1video,mpeg2video,h263,flv,vc1,wmv1,wmv2,wmv3,mjpeg,png,prores,dnxhd,gif,cinepak,tscc,tscc2,msrle,msvideo1,rawvideo,theora \
      --enable-decoder=aac,aac_latm,mp3,mp2,ac3,eac3,opus,vorbis,flac,alac,amrnb,amrwb,wmav1,wmav2,wmapro,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s32le,pcm_u8,pcm_f32le,pcm_alaw,pcm_mulaw,adpcm_ms,adpcm_ima_wav \
      --enable-encoder=mjpeg,rawvideo,pcm_s16le --enable-muxer=image2,rawvideo,pcm_s16le \
      --enable-filter=scale,format,aresample,aformat,anull,null,transpose,hflip,vflip,rotate,setpts,trim,atrim; \
    make -j"$(nproc)" ffmpeg; \
    install -s -m 0755 ffmpeg /out/bin/ffmpeg; \
    cp "$(ldconfig -p | awk '/libdav1d/ { print $NF; exit }')" /out/lib/

FROM debian:trixie-slim AS runtime

ARG IMAGE_SOURCE="https://github.com/tsrman/hermes-rs"

LABEL org.opencontainers.image.title="hermes-rs (hsr)" \
      org.opencontainers.image.description="Standalone Rust CLI and HTTP/SSE Runs API gateway for Hermes Agent" \
      org.opencontainers.image.source="${IMAGE_SOURCE}" \
      org.opencontainers.image.licenses="MIT"

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl tzdata; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 hsr; \
    useradd --uid 10001 --gid 10001 --home-dir /home/hsr --create-home --shell /usr/sbin/nologin hsr; \
    mkdir -p /data/profile /workspace; \
    chown -R 10001:10001 /data /workspace /home/hsr; \
    chmod 0700 /data/profile

COPY --from=builder --chmod=0755 /src/target/release/hsr /usr/local/bin/hsr
COPY --from=media /out/ /usr/local/

USER 10001:10001

ENV HOME=/home/hsr \
    HSR_HOME=/data/profile \
    API_SERVER_HOST=0.0.0.0 \
    API_SERVER_PORT=8642

WORKDIR /workspace

VOLUME ["/data/profile", "/workspace"]

EXPOSE 8642

STOPSIGNAL SIGTERM

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${API_SERVER_PORT:-8642}/health >/dev/null"]

ENTRYPOINT ["hsr"]
CMD ["gateway", "run", "--host", "0.0.0.0"]
