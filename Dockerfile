FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
# The git tag is the version (ADR 8); Cargo.toml and Cargo.lock hold a placeholder.
ARG VERSION=0.0.0
RUN sed -i "s/^version = \".*\"/version = \"$VERSION\"/" Cargo.toml \
    && sed -i "/^name = \"gatehouse\"\$/{n;s/.*/version = \"$VERSION\"/}" Cargo.lock \
    && cargo build --release --locked && mkdir /data

# No shell or package manager: only glibc, certificates, time zones and a user.
FROM gcr.io/distroless/cc-debian12:nonroot
LABEL org.opencontainers.image.source="https://github.com/marshalyard/gatehouse" \
      org.opencontainers.image.description="The API gateway: gives functions public addresses" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/gatehouse/
COPY --from=build /src/target/release/gatehouse /usr/local/bin/gatehouse
# A volume mounted here takes this owner, so that it can be written to.
COPY --from=build --chown=65532:65532 /data /var/lib/gatehouse
USER 65532:65532
EXPOSE 8040 8041
ENTRYPOINT ["/usr/local/bin/gatehouse"]
CMD ["run", "/etc/gatehouse/config.yaml"]
