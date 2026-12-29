// One client node per connection. Its socket carries one 10 ms block at
// a time in each direction. Neither side waits for a late block.
#include <pipewire/pipewire.h>
#include <pipewire/extensions/metadata.h>
#include <pipewire/filter.h>
#include <spa/utils/json.h>
#include <stdatomic.h>
#include <sys/socket.h>
#include <unistd.h>

enum { RATE = 48000, BLOCK = RATE / 100 };
static void *left, *right, *voice;
// The main loop hears selection changes and the audio thread sends them.
static atomic_bool output_selected;
static struct pw_metadata *defaults;
static uint32_t defaults_id;
static struct spa_hook defaults_listener;
static struct {
    float sound[BLOCK][2];
    uint8_t voice_ready;
    uint8_t output_selected;
} packet;
static int16_t speech[BLOCK];
static unsigned frame, phase;

static int default_changed(void *data, uint32_t subject, const char *key,
    const char *type, const char *value)
{
    if (subject != PW_ID_CORE || (key && !spa_streq(key, "default.audio.sink")))
        return 0;
    struct spa_json json, object;
    char field[16], name[64];
    spa_json_init(&json, value ? value : "", value ? strlen(value) : 0);
    bool selected = key && spa_json_enter_object(&json, &object) > 0 &&
        spa_json_get_string(&object, field, sizeof(field)) > 0 && spa_streq(field, "name") &&
        spa_json_get_string(&object, name, sizeof(name)) > 0 && spa_streq(name, "ipkvm.output");
    atomic_store_explicit(&output_selected, selected, memory_order_relaxed);
    return 0;
}

static void global_added(void *data, uint32_t id, uint32_t permissions,
    const char *type, uint32_t version, const struct spa_dict *props)
{
    if (defaults || !spa_streq(type, PW_TYPE_INTERFACE_Metadata) || !props ||
        !spa_streq(spa_dict_lookup(props, PW_KEY_METADATA_NAME), "default"))
        return;
    static const struct pw_metadata_events events = {
        PW_VERSION_METADATA_EVENTS, .property = default_changed,
    };
    defaults = pw_registry_bind(data, id, type, PW_VERSION_METADATA, 0);
    if (defaults) {
        defaults_id = id;
        pw_metadata_add_listener(defaults, &defaults_listener, &events, NULL);
    }
}

static void global_removed(void *data, uint32_t id)
{
    if (defaults && id == defaults_id) {
        spa_hook_remove(&defaults_listener);
        pw_proxy_destroy((struct pw_proxy *)defaults);
        defaults = NULL;
        atomic_store_explicit(&output_selected, false, memory_order_relaxed);
    }
}

static void exchange(void)
{
    ssize_t size = recv(STDIN_FILENO, speech, sizeof(speech), MSG_DONTWAIT);
    if (size == 0)
        _exit(0);
    if (size > 0)
        alarm(4);
    if (size != sizeof(speech))
        memset(speech, 0, sizeof(speech));
    packet.output_selected = atomic_load_explicit(&output_selected, memory_order_relaxed);
    if (send(STDIN_FILENO, &packet, sizeof(packet.sound) + 2, MSG_DONTWAIT) < 0 && errno != EAGAIN)
        _exit(1);
}

static void process(void *data, struct spa_io_position *position)
{
    unsigned n = position->clock.duration;
    unsigned rate = position->clock.rate.denom;
    float *l = left ? pw_filter_get_dsp_buffer(left, n) : NULL;
    float *r = right ? pw_filter_get_dsp_buffer(right, n) : NULL;
    float *v = voice ? pw_filter_get_dsp_buffer(voice, n) : NULL;
    // Playback alone can drive the filter before the voice port has a buffer.
    packet.voice_ready = v != NULL;
    // Keep the graph's clock, even when it cannot grant the requested rate.
    for (unsigned i = 0; i < n; i++) {
        if (v)
            v[i] = speech[frame] / 32768.f;
        phase += RATE;
        while (phase >= rate) {
            phase -= rate;
            packet.sound[frame][0] = l ? l[i] : 0;
            packet.sound[frame][1] = r ? r[i] : 0;
            if (++frame == BLOCK) {
                frame = 0;
                exchange();
            }
        }
    }
}

static void *port(struct pw_filter *filter, enum pw_direction direction, const char *name)
{
    return pw_filter_add_port(filter, direction, PW_FILTER_PORT_FLAG_MAP_BUFFERS, 1,
        pw_properties_new(PW_KEY_PORT_NAME, name,
            PW_KEY_FORMAT_DSP, "32 bit float mono audio", NULL), NULL, 0);
}

static void closed(void *data, int fd, uint32_t mask)
{
    pw_main_loop_quit(data);
}

int main(int argc, char **argv)
{
    if (argc != 2)
        return 1;
    // A stalled service cannot keep the room silent. A dead one closes
    // the socket even when PipeWire has stopped calling process().
    alarm(4);
    pw_init(&argc, &argv);
    struct pw_main_loop *loop = pw_main_loop_new(NULL);
    struct pw_loop *main = pw_main_loop_get_loop(loop);
    pw_loop_add_io(main, STDIN_FILENO, SPA_IO_HUP | SPA_IO_ERR, false, closed, loop);
    const struct pw_filter_events events = { PW_VERSION_FILTER_EVENTS, .process = process };
    struct pw_filter *filter = pw_filter_new_simple(main, "jetkvm-desktop",
        pw_properties_new(PW_KEY_NODE_NAME, "ipkvm.viewer", "ipkvm.route", argv[1],
            PW_KEY_NODE_LATENCY, "128/48000", PW_KEY_NODE_RATE, "1/48000", NULL), &events, NULL);
    if (!filter)
        return 1;
    if (!spa_streq(argv[1], "microphone")) {
        left = port(filter, PW_DIRECTION_INPUT, "left");
        right = port(filter, PW_DIRECTION_INPUT, "right");
        if (!left || !right)
            return 1;
    }
    if (!spa_streq(argv[1], "sound")) {
        voice = port(filter, PW_DIRECTION_OUTPUT, "voice");
        if (!voice)
            return 1;
    }
    if (pw_filter_connect(filter, PW_FILTER_FLAG_RT_PROCESS, NULL, 0) < 0)
        return 1;
    struct spa_hook registry_listener;
    if (left) {
        struct pw_registry *registry = pw_core_get_registry(pw_filter_get_core(filter),
            PW_VERSION_REGISTRY, 0);
        static const struct pw_registry_events registry_events = {
            PW_VERSION_REGISTRY_EVENTS, .global = global_added, .global_remove = global_removed,
        };
        if (registry)
            pw_registry_add_listener(registry, &registry_listener, &registry_events, registry);
    }
    return pw_main_loop_run(loop);
}
