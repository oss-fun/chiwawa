#!/bin/sh
# Runs a wasm32-wasip3 build of chiwawa with wasmtime and the options that are necessary for this build.
#
# The caller gives the `--dir` options, the component, and the arguments of the component.
# WASMTIME_P3 is the path of the wasmtime that this script runs, and its default is the first `wasmtime` on PATH.
# wasmtime 48 and subsequent releases do not accept `-S threads`, which is necessary for the wasm32-wasip1-threads build.
# Thus WASMTIME_P3 lets a newer wasmtime run this build while an older wasmtime stays first on PATH.
# The option `-W component-model-threading` lets the component use the threads of the Component Model.
# The option `-S cli-exit-with-code=y` lets the component give its exit code.
# The options `-S inherit-network=y` and `-S allow-ip-name-lookup=y` let the guest use the network of the host.

exec "${WASMTIME_P3:-wasmtime}" run -W component-model-threading -S cli-exit-with-code=y -S inherit-network=y -S allow-ip-name-lookup=y "$@"
