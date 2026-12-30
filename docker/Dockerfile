# thumbreel with jellyfin-ffmpeg, which brings its own libva and VAAPI drivers (iHD, i965, radeonsi) and has
# tonemapx and CUDA. No Rust build here: the context's bin/ holds the release binaries, named by Docker arch
# (bin/thumbreel-amd64, bin/thumbreel-arm64); the release workflow puts them there.
FROM debian:bookworm-slim
ARG TARGETARCH
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gnupg \
 && curl -fsSL https://repo.jellyfin.org/jellyfin_team.gpg.key | gpg --dearmor -o /usr/share/keyrings/jellyfin.gpg \
 && echo "deb [signed-by=/usr/share/keyrings/jellyfin.gpg] https://repo.jellyfin.org/debian bookworm main" \
      > /etc/apt/sources.list.d/jellyfin.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends jellyfin-ffmpeg7 \
 && apt-get purge -y curl gnupg \
 && apt-get autoremove -y \
 && rm -rf /var/lib/apt/lists/*
COPY --chmod=755 bin/thumbreel-${TARGETARCH} /usr/local/bin/thumbreel
# Plex's config volume goes at /config, where thumbreel looks by default; state (lock, HALTED, failed-parts) at /state
ENV THUMBREEL_FFMPEG=/usr/lib/jellyfin-ffmpeg/ffmpeg \
    STATE_DIRECTORY=/state
VOLUME /state
ENTRYPOINT ["/usr/local/bin/thumbreel"]
CMD ["--every", "300"]
