#define _GNU_SOURCE
#include <unistd.h>
#include <dlfcn.h>
#include <pthread.h>
#include <stdatomic.h>
#include <time.h>
#include <pipewire/pipewire.h>
#include <pipewire/extensions/metadata.h>
#include <pipewire/filter.h>

#define PIPEWIRE(F) \
    F(pw_init) F(pw_loop_new) F(pw_loop_destroy) \
    F(pw_context_new) F(pw_context_connect) F(pw_context_destroy) F(pw_core_disconnect) \
    F(pw_properties_new) F(pw_properties_new_dict) F(pw_properties_new_string) \
    F(pw_properties_get) F(pw_properties_free) F(pw_proxy_destroy) \
    F(pw_proxy_add_listener) F(pw_proxy_get_user_data) \
    F(pw_filter_new) F(pw_filter_add_listener) F(pw_filter_add_port) F(pw_filter_connect) \
    F(pw_filter_destroy) F(pw_filter_get_state) F(pw_filter_get_node_id) F(pw_filter_get_dsp_buffer)

#define DECLARE(name) static __typeof__(name) *p_##name;
PIPEWIRE(DECLARE)

static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool loaded;

static void load(void)
{
    void *lib = dlopen("libpipewire-0.3.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!lib)
        return;
#define LOAD(name) p_##name = dlsym(lib, #name); if (!p_##name) { dlclose(lib); return; }
    PIPEWIRE(LOAD)
    p_pw_init(NULL, NULL);
    loaded = true;
}

enum { OUTPUT, INPUT, DEVICES };
enum { LEFT, RIGHT, VOICE, CHANNELS };
enum { RATE = 48000, BLOCK = RATE / 100 };
enum { EMPTY, CAPTURED, ANSWERED };
enum { OUTPUT_READY = 1, INPUT_READY = 2 };

// One 1024-frame callback can finish a partial block and two whole ones.
enum { BLOCKS = 3 };
struct block {
    atomic_int state;
    float captured[BLOCK][2];
    int16_t answer[BLOCK];
    bool voice_ready;
};
static const char *names[] = { "ipkvm.output", "ipkvm.input" };
static const char *classes[] = { "Audio/Sink", "Audio/Source/Virtual" };

struct global {
    struct spa_list entry;
    struct pw_properties *props;
    uint32_t id;
    enum { NODE, PORT, LINK } type;
};

typedef void (*exchange)(void *, const float *, bool, int16_t *);

struct audio {
    struct pw_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_metadata *metadata;
    struct spa_hook core_events, registry_events, metadata_events, filter_events;
    struct spa_list globals;
    int pending, done;
    bool changed, lost, remove;
    bool hear, speak;
    int available;
    uint64_t retry_at;
    char *defaults[DEVICES];
    const char *cache;
    const char *configured[DEVICES];
    struct pw_filter *filter;
    struct spa_source *block_event;
    struct block blocks[BLOCKS];
    unsigned capture, encode, play;
    void *ports[CHANNELS];
    exchange transfer;
    void *data;
    float sound[BLOCK][2];
    int16_t speech[BLOCK];
    unsigned frame, phase;
};

static const char *prop(const struct global *g, const char *key)
{
    return p_pw_properties_get(g->props, key);
}

static uint32_t id(const struct global *g, const char *key)
{
    const char *value = prop(g, key);
    return value ? strtoul(value, NULL, 10) : SPA_ID_INVALID;
}

static uint32_t node(struct audio *a, const char *name, const char *kind)
{
    struct global *g;
    spa_list_for_each(g, &a->globals, entry)
        if (g->type == NODE && spa_streq(prop(g, PW_KEY_NODE_NAME), name) &&
            (spa_streq(prop(g, PW_KEY_MEDIA_CLASS), kind) ||
             (spa_streq(kind, "Audio/Source") && spa_streq(prop(g, PW_KEY_MEDIA_CLASS), classes[INPUT]))))
            return g->id;
    return SPA_ID_INVALID;
}

static uint32_t port(struct audio *a, uint32_t owner, const char *direction, const char *name)
{
    struct global *g;
    spa_list_for_each(g, &a->globals, entry)
        if (g->type == PORT && id(g, PW_KEY_NODE_ID) == owner &&
            spa_streq(prop(g, PW_KEY_PORT_DIRECTION), direction) &&
            (spa_streq(prop(g, PW_KEY_PORT_NAME), name) ||
             spa_streq(prop(g, PW_KEY_AUDIO_CHANNEL), name)))
            return g->id;
    return SPA_ID_INVALID;
}

static void save_defaults(struct audio *a)
{
    if (!a->cache)
        return;
    char *temp;
    if (asprintf(&temp, "%s.XXXXXX", a->cache) < 0)
        return;
    int fd = mkstemp(temp);
    if (fd >= 0) {
        bool written = dprintf(fd, "%s\n%s\n", a->defaults[0] ?: "", a->defaults[1] ?: "") >= 0;
        if (close(fd) == 0 && written)
            rename(temp, a->cache);
        unlink(temp);
    }
    free(temp);
}

static int read_default(void *data, uint32_t subject, const char *key, const char *type __attribute__((unused)), const char *value)
{
    struct audio *a = data;
    int i = spa_streq(key, "default.audio.sink") ? OUTPUT : INPUT;
    if (subject || !value || a->defaults[i] || (i == INPUT && !spa_streq(key, "default.audio.source")))
        return 0;
    struct pw_properties *props = p_pw_properties_new_string(value);
    const char *name = props ? p_pw_properties_get(props, "name") : NULL;
    if (name && !spa_strstartswith(name, "ipkvm.") &&
        node(a, name, i == OUTPUT ? classes[OUTPUT] : "Audio/Source") != SPA_ID_INVALID) {
        a->defaults[i] = strdup(name);
        save_defaults(a);
        a->changed = true;
    }
    if (props)
        p_pw_properties_free(props);
    return 0;
}

static void release(void *proxy)
{
    if (proxy)
        p_pw_proxy_destroy(proxy);
}

static void added(void *data, uint32_t n, uint32_t permissions __attribute__((unused)), const char *type,
                  uint32_t version __attribute__((unused)), const struct spa_dict *props)
{
    struct audio *a = data;
    if (!props)
        return;
    if (spa_streq(type, PW_TYPE_INTERFACE_Metadata) &&
        spa_streq(spa_dict_lookup(props, PW_KEY_METADATA_NAME), "default")) {
        static const struct pw_metadata_events events = { PW_VERSION_METADATA_EVENTS, .property = read_default };
        // A session manager that starts again brings a new one.
        release(a->metadata);
        a->metadata = pw_registry_bind(a->registry, n, type, PW_VERSION_METADATA, 0);
        if (a->metadata)
            pw_metadata_add_listener(a->metadata, &a->metadata_events, &events, a);
        a->pending = pw_core_sync(a->core, PW_ID_CORE, 0);
        return;
    }
    int kind = spa_streq(type, PW_TYPE_INTERFACE_Node) ? NODE :
               spa_streq(type, PW_TYPE_INTERFACE_Port) ? PORT :
               spa_streq(type, PW_TYPE_INTERFACE_Link) ? LINK : -1;
    if (kind < 0)
        return;
    struct global *g = calloc(1, sizeof(*g));
    if (g && (g->props = p_pw_properties_new_dict(props))) {
        g->id = n;
        g->type = kind;
        spa_list_append(&a->globals, &g->entry);
        a->changed = true;
    } else {
        free(g);
    }
}

static void forget(struct global *g)
{
    spa_list_remove(&g->entry);
    p_pw_properties_free(g->props);
    free(g);
}

static void removed(void *data, uint32_t n)
{
    struct audio *a = data;
    struct global *g;
    spa_list_for_each(g, &a->globals, entry)
        if (g->id == n) {
            forget(g);
            a->changed = true;
            return;
        }
}

static void proxy_removed(void *data)
{
    p_pw_proxy_destroy(data);
}

static void create(struct audio *a, const char *factory, const char *type,
                   unsigned version, struct pw_properties *props)
{
    if (!props)
        return;
    struct pw_proxy *proxy = pw_core_create_object(a->core, factory, type, version, &props->dict, sizeof(struct spa_hook));
    p_pw_properties_free(props);
    static const struct pw_proxy_events events = { PW_VERSION_PROXY_EVENTS, .removed = proxy_removed };
    if (proxy)
        p_pw_proxy_add_listener(proxy, p_pw_proxy_get_user_data(proxy), &events, proxy);
}

static void device(struct audio *a, int i)
{
    create(a, "adapter", PW_TYPE_INTERFACE_Node, PW_VERSION_NODE, p_pw_properties_new(
        PW_KEY_FACTORY_NAME, "support.null-audio-sink", PW_KEY_NODE_NAME, names[i],
        PW_KEY_NODE_DESCRIPTION, "jetkvm-desktop", PW_KEY_MEDIA_CLASS, classes[i],
        PW_KEY_OBJECT_LINGER, "true", PW_KEY_NODE_PASSIVE, i == OUTPUT ? "out" : "in",
        "audio.position", i == OUTPUT ? "[ FL FR ]" : "[ MONO ]",
        "adapter.auto-port-config", "{ mode = dsp monitor = true position = preserve }", NULL));
}

static void link_port(struct audio *a, uint32_t ours, uint32_t peer, bool voice, bool local)
{
    if (ours == SPA_ID_INVALID)
        return;
    const char *near = voice ? PW_KEY_LINK_INPUT_PORT : PW_KEY_LINK_OUTPUT_PORT;
    const char *far = voice ? PW_KEY_LINK_OUTPUT_PORT : PW_KEY_LINK_INPUT_PORT;
    bool found = false;
    struct global *g;
    spa_list_for_each(g, &a->globals, entry) {
        if (g->type != LINK || id(g, near) != ours)
            continue;
        uint32_t n = id(g, far);
        if (n == peer && !found)
            found = true;
        else if (voice || spa_streq(prop(g, PW_KEY_OBJECT_PATH), "ipkvm.route"))
            pw_registry_destroy(a->registry, g->id);
    }
    if (found || peer == SPA_ID_INVALID)
        return;
    char n[16], f[16];
    snprintf(n, sizeof(n), "%u", ours);
    snprintf(f, sizeof(f), "%u", peer);
    create(a, "link-factory", PW_TYPE_INTERFACE_Link, PW_VERSION_LINK, p_pw_properties_new(
        near, n, far, f, PW_KEY_OBJECT_PATH, "ipkvm.route",
        PW_KEY_OBJECT_LINGER, local ? "true" : "false",
        PW_KEY_LINK_PASSIVE, local ? "true" : "false", NULL));
}

static void route_devices(struct audio *a, uint32_t output, uint32_t input)
{
    uint32_t out = node(a, a->configured[OUTPUT] ? a->configured[OUTPUT] : a->defaults[OUTPUT], classes[OUTPUT]);
    uint32_t in = node(a, a->configured[INPUT] ? a->configured[INPUT] : a->defaults[INPUT], "Audio/Source");
    uint32_t viewer = a->filter ? p_pw_filter_get_node_id(a->filter) : SPA_ID_INVALID;
    uint32_t left = port(a, viewer, "in", "left"), right = port(a, viewer, "in", "right");
    uint32_t voice = port(a, viewer, "out", "voice");
    uint32_t mono = port(a, out, "in", "MONO");
    uint32_t our_left = port(a, output, "out", "monitor_FL");
    uint32_t our_right = port(a, output, "out", "monitor_FR");
    uint32_t our_voice = port(a, input, "in", "input_MONO");
    bool playback = our_left != SPA_ID_INVALID && our_right != SPA_ID_INVALID &&
                    port(a, output, "in", "playback_FL") != SPA_ID_INVALID &&
                    port(a, output, "in", "playback_FR") != SPA_ID_INVALID;
    bool recording = our_voice != SPA_ID_INVALID && port(a, input, "out", "capture_MONO") != SPA_ID_INVALID;
    a->available = (playback ? OUTPUT_READY : 0) | (recording ? INPUT_READY : 0);
    link_port(a, our_left, a->hear ? left : mono != SPA_ID_INVALID ? mono : port(a, out, "in", "FL"), false, !a->hear);
    link_port(a, our_right, a->hear ? right : mono != SPA_ID_INVALID ? mono : port(a, out, "in", "FR"), false, !a->hear);
    uint32_t mic = port(a, in, "out", "MONO");
    link_port(a, our_voice, a->speak ? voice : mic != SPA_ID_INVALID ? mic : port(a, in, "out", "FL"),
              true, !a->speak);
}

static void reconcile(struct audio *a)
{
    uint32_t devices[] = { node(a, names[OUTPUT], classes[OUTPUT]), node(a, names[INPUT], classes[INPUT]) };
    for (int i = 0; i < DEVICES; ++i) {
        if (a->remove && devices[i] != SPA_ID_INVALID)
            pw_registry_destroy(a->registry, devices[i]);
        if (!a->remove && devices[i] == SPA_ID_INVALID)
            device(a, i);
    }
    if (!a->remove)
        route_devices(a, devices[OUTPUT], devices[INPUT]);
}

static void done(void *data, uint32_t n __attribute__((unused)), int seq)
{
    ((struct audio *)data)->done = seq;
}

static void error(void *data, uint32_t n __attribute__((unused)), int seq __attribute__((unused)),
                  int res, const char *message __attribute__((unused)))
{
    if (res == -EPIPE)
        ((struct audio *)data)->lost = true;
}

static void block_ready(void *data, uint64_t count __attribute__((unused)))
{
    struct audio *a = data;
    // PipeWire can deliver several wakeups together.
    for (int i = 0; a->transfer && i < BLOCKS; ++i) {
        struct block *b = &a->blocks[a->encode];
        if (atomic_load_explicit(&b->state, memory_order_acquire) != CAPTURED)
            break;
        a->transfer(a->data, b->captured[0], b->voice_ready && (a->available & INPUT_READY), b->answer);
        atomic_store_explicit(&b->state, ANSWERED, memory_order_release);
        a->encode = (a->encode + 1) % BLOCKS;
    }
}

static void exchange_block(struct audio *a, bool voice_ready)
{
    struct block *reply = &a->blocks[a->play];
    if (atomic_load_explicit(&reply->state, memory_order_acquire) == ANSWERED) {
        memcpy(a->speech, reply->answer, sizeof(a->speech));
        atomic_store_explicit(&reply->state, EMPTY, memory_order_relaxed);
        a->play = (a->play + 1) % BLOCKS;
    } else {
        memset(a->speech, 0, sizeof(a->speech));
    }
    // Drop late blocks so the graph never waits for the encoder.
    struct block *b = &a->blocks[a->capture];
    if (atomic_load_explicit(&b->state, memory_order_relaxed) != EMPTY)
        return;
    memcpy(b->captured, a->sound, sizeof(a->sound));
    b->voice_ready = voice_ready;
    atomic_store_explicit(&b->state, CAPTURED, memory_order_release);
    a->capture = (a->capture + 1) % BLOCKS;
    pw_loop_signal_event(a->loop, a->block_event);
}

static void process(void *data, struct spa_io_position *position)
{
    struct audio *a = data;
    // Without a clock there is no time to fill, and the loop below would never end.
    if (!position || !position->clock.rate.denom)
        return;
    unsigned n = position->clock.duration, rate = position->clock.rate.denom;
    float *buffers[CHANNELS];
    for (int c = 0; c < CHANNELS; ++c)
        buffers[c] = a->ports[c] ? p_pw_filter_get_dsp_buffer(a->ports[c], n) : NULL;
    for (unsigned i = 0; i < n; ++i) {
        if (buffers[VOICE])
            buffers[VOICE][i] = a->speech[a->frame] / 32768.f;
        a->phase += RATE;
        while (a->phase >= rate) {
            a->phase -= rate;
            for (int c = LEFT; c <= RIGHT; ++c)
                a->sound[a->frame][c] = buffers[c] ? buffers[c][i] : 0;
            if (++a->frame == BLOCK) {
                a->frame = 0;
                exchange_block(a, buffers[VOICE] != NULL);
            }
        }
    }
}

void ipkvm_audio_route(struct audio *a, bool hear, bool speak)
{
    if (a->filter)
        p_pw_filter_destroy(a->filter);
    a->filter = NULL;
    a->changed = true;
    a->hear = hear;
    a->speak = speak;
    a->retry_at = 0;
}

static void open_filter(struct audio *a)
{
    a->capture = a->encode = a->play = 0;
    for (int i = 0; i < BLOCKS; ++i)
        atomic_init(&a->blocks[i].state, EMPTY);
    a->frame = a->phase = 0;
    memset(a->speech, 0, sizeof(a->speech));
    a->filter = p_pw_filter_new(a->core, "jetkvm-desktop", p_pw_properties_new(
        PW_KEY_NODE_NAME, "ipkvm.viewer", PW_KEY_NODE_LATENCY, "128/48000", PW_KEY_NODE_RATE, "1/48000", NULL));
    if (!a->filter)
        return;
    static const struct pw_filter_events events = { PW_VERSION_FILTER_EVENTS, .process = process };
    p_pw_filter_add_listener(a->filter, &a->filter_events, &events, a);
    const char *labels[] = { "left", "right", "voice" };
    for (int c = 0; c < CHANNELS; ++c) {
        bool voice = c == VOICE;
        bool wanted = voice ? a->speak : a->hear;
        a->ports[c] = wanted ? p_pw_filter_add_port(a->filter,
            voice ? PW_DIRECTION_OUTPUT : PW_DIRECTION_INPUT, PW_FILTER_PORT_FLAG_MAP_BUFFERS, 1,
            p_pw_properties_new(PW_KEY_PORT_NAME, labels[c], PW_KEY_FORMAT_DSP, "32 bit float mono audio", NULL),
            NULL, 0) : NULL;
        if (wanted && !a->ports[c])
            goto failed;
    }
    if (p_pw_filter_connect(a->filter, PW_FILTER_FLAG_RT_PROCESS, NULL, 0) >= 0)
        return;
failed:
    p_pw_filter_destroy(a->filter);
    a->filter = NULL;
}

int ipkvm_audio_step(struct audio *a, exchange transfer, void *data)
{
    if (a->filter && p_pw_filter_get_state(a->filter, NULL) <= PW_FILTER_STATE_UNCONNECTED) {
        p_pw_filter_destroy(a->filter);
        a->filter = NULL;
        a->changed = true;
    }
    if ((a->hear || a->speak) && !a->filter) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        uint64_t ms = (uint64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
        if (ms >= a->retry_at) {
            a->retry_at = ms + 250;
            open_filter(a);
        }
    }
    a->transfer = transfer;
    a->data = data;
    int result = pw_loop_iterate(a->loop, 20);
    a->transfer = NULL;
    if (result < 0 && result != -EINTR)
        a->lost = true;
    if (a->lost)
        return -1;
    if (a->changed && a->done == a->pending) {
        a->changed = false;
        reconcile(a);
        a->pending = pw_core_sync(a->core, PW_ID_CORE, 0);
    }
    if (transfer && a->speak && (!a->filter || !(a->available & INPUT_READY)))
        transfer(data, NULL, false, NULL);
    return a->remove ? a->done == a->pending : a->available;
}

static void flush_graph(struct audio *a)
{
    a->pending = pw_core_sync(a->core, PW_ID_CORE, 0);
    for (int i = 0; i < 10 && a->pending >= 0 && a->done != a->pending && !a->lost; ++i)
        pw_loop_iterate(a->loop, 20);
}

void ipkvm_audio_close(struct audio *a)
{
    if (!a->remove && a->core && !a->lost) {
        ipkvm_audio_route(a, false, false);
        // See which links survived earlier changes before restoring the local routes.
        flush_graph(a);
        if (!a->lost) {
            route_devices(a, node(a, names[OUTPUT], classes[OUTPUT]), node(a, names[INPUT], classes[INPUT]));
            flush_graph(a);
        }
    }
    if (a->filter)
        p_pw_filter_destroy(a->filter);
    release(a->metadata);
    release(a->registry);
    if (a->core)
        p_pw_core_disconnect(a->core);
    if (a->context)
        p_pw_context_destroy(a->context);
    if (a->loop) {
        if (a->block_event)
            pw_loop_destroy_source(a->loop, a->block_event);
        pw_loop_leave(a->loop);
        p_pw_loop_destroy(a->loop);
    }
    struct global *g, *next;
    spa_list_for_each_safe(g, next, &a->globals, entry)
        forget(g);
    for (int i = 0; i < DEVICES; ++i)
        free(a->defaults[i]);
    free(a);
}

struct audio *ipkvm_audio_open(const char *const *configured, const char *cache, bool remove)
{
    pthread_once(&once, load);
    struct audio *a = loaded ? calloc(1, sizeof(*a)) : NULL;
    if (!a)
        return NULL;
    spa_list_init(&a->globals);
    a->remove = remove;
    a->changed = true;
    if (!(a->loop = p_pw_loop_new(NULL)))
        goto failed;
    pw_loop_enter(a->loop);
    a->block_event = pw_loop_add_event(a->loop, block_ready, a);
    if (!a->block_event || !(a->context = p_pw_context_new(a->loop, NULL, 0)) ||
        !(a->core = p_pw_context_connect(a->context, NULL, 0)))
        goto failed;
    a->cache = cache;
    FILE *file = cache ? fopen(cache, "r") : NULL;
    for (int i = 0; i < DEVICES; ++i) {
        if (configured && configured[i] && !spa_strstartswith(configured[i], "ipkvm."))
            a->configured[i] = configured[i];
        char *line = NULL;
        size_t size = 0;
        if (file && getline(&line, &size, file) > 1)
            a->defaults[i] = strndup(line, strcspn(line, "\n"));
        free(line);
    }
    if (file)
        fclose(file);
    static const struct pw_core_events core = { PW_VERSION_CORE_EVENTS, .done = done, .error = error };
    static const struct pw_registry_events registry = { PW_VERSION_REGISTRY_EVENTS, .global = added, .global_remove = removed };
    pw_core_add_listener(a->core, &a->core_events, &core, a);
    a->registry = pw_core_get_registry(a->core, PW_VERSION_REGISTRY, 0);
    pw_registry_add_listener(a->registry, &a->registry_events, &registry, a);
    a->pending = pw_core_sync(a->core, PW_ID_CORE, 0);
    return a;
failed:
    ipkvm_audio_close(a);
    return NULL;
}
