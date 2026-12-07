#!/bin/sh
# Recompile the SPIR-V that src/gfx.rs embeds with include_bytes!.
# The .spv files are committed, so building the crate doesn't need a shader
# compiler. Run this after editing a shader (Arch: pacman -S shaderc).
set -e
cd "$(dirname "$0")"
for s in boxes.vert boxes.frag mesh.vert mesh.frag; do
    glslc --target-env=vulkan1.1 -O "$s" -o "$s.spv"
done
