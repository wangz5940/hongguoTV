ARG RUST_IMAGE=rust:alpine
ARG ALPINE_IMAGE=alpine:3.22

FROM ${RUST_IMAGE} AS builder
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY rust-core ./rust-core
COPY rust-desktop ./rust-desktop
COPY assets/brand/logo-pixel.png ./assets/brand/logo-pixel.png
COPY kotlin-tv/app/src/main/res/drawable-nodpi/brand_mark.png ./kotlin-tv/app/src/main/res/drawable-nodpi/brand_mark.png
RUN cargo build --release --locked --no-default-features --manifest-path rust-desktop/Cargo.toml

FROM ${ALPINE_IMAGE}
RUN apk add --no-cache ca-certificates tzdata
ENV TZ=Asia/Shanghai
ENV HONGGUO_RUST_DATA_DIR=/data
ENV HONGGUO_LISTEN=0.0.0.0:7701
WORKDIR /data
COPY --from=builder /src/rust-desktop/target/release/hongguo-desktop /usr/local/bin/hongguo-desktop
EXPOSE 7701
VOLUME ["/data"]
ENTRYPOINT ["/usr/local/bin/hongguo-desktop"]
CMD ["--serve", "--listen", "0.0.0.0:7701"]
