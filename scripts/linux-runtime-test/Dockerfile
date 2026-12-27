# Linux runtime test image: Xvfb + XTest + AT-SPI2 + a GTK3 fixture app.
FROM rust:1.94.1-slim-bookworm
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      xvfb x11-utils dbus at-spi2-core python3 python3-gi gir1.2-gtk-3.0 fonts-dejavu-core \
 && rm -rf /var/lib/apt/lists/*
ENV CARGO_TARGET_DIR=/build
WORKDIR /src
