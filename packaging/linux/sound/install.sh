set -eu
module=$(pkg-config --variable=moduledir libpipewire-0.3)/libpipewire-module-ipkvm.so
viewer=/usr/local/libexec/ipkvm-pipewire
if [ "$1" = remove ]; then
    rm -f "$module" "$viewer"
    exit
fi
# Never truncate a shared object that a running server has mapped.
cc -O2 -Wall -Werror -shared -fPIC -Wl,-z,defs switch.c \
    $(pkg-config --cflags --libs libpipewire-0.3) -o switch.so
cc -O2 -Wall -Werror viewer.c $(pkg-config --cflags --libs libpipewire-0.3) -o client
install -D -m 755 client "$viewer.new"
mv -f "$viewer.new" "$viewer"
install -m 644 switch.so "$module.new"
mv -f "$module.new" "$module"
