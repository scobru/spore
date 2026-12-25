#!/usr/bin/env bash
# What the CI needs to build Spore's Linux packages on Ubuntu 22.04 (release.yml, and the AppImage job in e2e.yml).
set -euo pipefail
packages=(
  libwebkit2gtk-4.1-dev
  libgtk-3-dev
  libayatana-appindicator3-dev
  libglib2.0-dev
  librsvg2-dev
  patchelf
  libasound2-dev
  libpulse-dev
  libssl-dev
  build-essential
  curl
  wget
  file
  xdg-utils
  # The AppImage carries every GStreamer plugin installed here (bundleMediaFramework in tauri.conf.json): the WAV,
  # FLAC, MP3, Ogg, Opus and PulseAudio ones, and libav for AAC/M4A and AIFF.
  gstreamer1.0-plugins-base
  gstreamer1.0-plugins-good
  gstreamer1.0-pulseaudio
  gstreamer1.0-libav
)
sudo apt-get update
sudo apt-get install -y "${packages[@]}"
