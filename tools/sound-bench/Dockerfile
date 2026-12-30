ARG BASE=debian:12
FROM ${BASE}
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    pipewire-bin pipewire-pulse wireplumber dbus-daemon python3 gcc libc6-dev pkg-config libpipewire-0.3-dev
WORKDIR /bench
COPY src/direct/pipewire.c ./
RUN gcc -shared -fPIC -Wall -Werror -O2 pipewire.c $(pkg-config --cflags libpipewire-0.3) -ldl -o pipewire.so
COPY tools/sound-bench/probe.c ./
RUN gcc -Wall -Werror -O2 probe.c $(pkg-config --cflags --libs libpipewire-0.3) -o probe
COPY tools/sound-bench/isolate.sh tools/sound-bench/bench.py ./
CMD ["timeout", "60", "sh", "isolate.sh"]
