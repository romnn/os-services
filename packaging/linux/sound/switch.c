// The server owns the devices and the links behind them. Only the viewer
// ports belong to the service, so even a killed service gives both back.
#include <pipewire/impl.h>

enum { LEFT, RIGHT, VOICE, CHANNELS };
enum { OUTPUT, INPUT, QUIET, DEVICES };

struct route {
    struct pw_impl_module *module;
    struct pw_context *context;
    struct pw_properties *settings;
    struct spa_hook listener, lifetime;
    struct spa_source *event;
    struct pw_impl_node *devices[DEVICES];
    struct pw_impl_link *links[CHANNELS];
    uint64_t viewer;
};

struct ports {
    struct route *route;
    struct pw_impl_port *local[CHANNELS], *remote[CHANNELS], *ours[CHANNELS];
    struct pw_impl_port *capture, *silence;
    struct pw_impl_node *viewer;
};

static struct pw_impl_node *device(struct route *r, const char *name, const char *kind,
                                   const char *position)
{
    struct pw_impl_factory *factory = pw_context_find_factory(r->context, "adapter");
    if (!factory)
        return NULL;
    struct pw_properties *props = pw_properties_new(
        PW_KEY_FACTORY_NAME, "support.null-audio-sink",
        PW_KEY_NODE_NAME, name, PW_KEY_NODE_DESCRIPTION, "jetkvm-desktop",
        PW_KEY_MEDIA_CLASS, kind, "audio.position", position,
        "adapter.auto-port-config", "{ mode = dsp monitor = true position = preserve }",
        NULL);
    return pw_impl_factory_create_object(factory, NULL, PW_TYPE_INTERFACE_Node,
                                         PW_VERSION_NODE, props, SPA_ID_INVALID);
}

static struct pw_impl_link *connect_ports(struct route *r, struct pw_impl_port *out,
                                          struct pw_impl_port *in, bool passive)
{
    struct pw_properties *props = passive ? pw_properties_new(PW_KEY_LINK_PASSIVE, "true", NULL) : NULL;
    struct pw_impl_link *link = pw_context_create_link(r->context, out, in, NULL, props, 0);
    if (link && pw_impl_link_register(link, NULL) < 0) {
        pw_impl_link_destroy(link);
        return NULL;
    }
    return link;
}

static int silence(void *data, struct pw_global *global)
{
    struct ports *p = data;
    if (!pw_global_is_type(global, PW_TYPE_INTERFACE_Link))
        return 0;
    struct pw_impl_link *link = pw_global_get_object(global);
    if (pw_impl_link_get_output(link) != p->capture)
        return 0;
    struct pw_impl_port *in = pw_impl_link_get_input(link);
    if (!p->silence || !connect_ports(p->route, p->silence, in, false))
        return -EIO;
    pw_impl_link_destroy(link);
    return 1;
}

static int find_ports(void *data, struct pw_global *global)
{
    struct ports *p = data;
    struct route *r = p->route;
    if (!pw_global_is_type(global, PW_TYPE_INTERFACE_Port))
        return 0;
    struct pw_impl_port *port = pw_global_get_object(global);
    struct pw_impl_node *node = pw_impl_port_get_node(port);
    const struct pw_properties *props = pw_impl_node_get_properties(node);
    const char *name = pw_properties_get(props, PW_KEY_NODE_NAME);
    const char *kind = pw_properties_get(props, PW_KEY_MEDIA_CLASS);
    const struct pw_properties *info = pw_impl_port_get_properties(port);
    const char *label = pw_properties_get(info, PW_KEY_PORT_NAME);
    const char *channel = pw_properties_get(info, "audio.channel");
    bool input = pw_impl_port_get_direction(port) == PW_DIRECTION_INPUT;

    if (node == r->devices[OUTPUT]) {
        if (spa_streq(label, "monitor_FL"))
            p->ours[LEFT] = port;
        if (spa_streq(label, "monitor_FR"))
            p->ours[RIGHT] = port;
    } else if (node == r->devices[INPUT]) {
        if (input)
            p->ours[VOICE] = port;
        else
            p->capture = port;
    } else if (node == r->devices[QUIET]) {
        if (!input)
            p->silence = port;
    } else if (spa_streq(name, "ipkvm.viewer")) {
        // Do not combine a departing viewer's ports with its successor's.
        if (p->viewer && p->viewer != node)
            return 0;
        p->viewer = node;
        if (input && spa_streq(label, "left"))
            p->remote[LEFT] = port;
        if (input && spa_streq(label, "right"))
            p->remote[RIGHT] = port;
        if (!input && spa_streq(label, "voice"))
            p->remote[VOICE] = port;
    } else if (name && input && spa_streq(kind, "Audio/Sink") &&
               spa_streq(name, pw_properties_get(r->settings, "speakers"))) {
        if (spa_streq(channel, "FL") || spa_streq(channel, "MONO"))
            p->local[LEFT] = port;
        if (spa_streq(channel, "FR") || spa_streq(channel, "MONO"))
            p->local[RIGHT] = port;
    } else if (name && !input && (spa_streq(kind, "Audio/Source") || spa_streq(kind, "Audio/Source/Virtual")) &&
               spa_streq(name, pw_properties_get(r->settings, "microphone"))) {
        if (spa_streq(channel, "MONO") || spa_streq(channel, "FL"))
            p->local[VOICE] = port;
    }
    return 0;
}

static bool relink(struct route *r, int channel, struct pw_impl_port *out,
                   struct pw_impl_port *in, bool passive)
{
    struct pw_impl_link *link = r->links[channel];
    if (link && pw_impl_link_get_input(link) == in && pw_impl_link_get_output(link) == out)
        return true;
    if (link)
        pw_impl_link_destroy(link);
    if (!in || !out)
        return true;
    r->links[channel] = connect_ports(r, out, in, passive);
    return r->links[channel] != NULL;
}

static bool playback(struct ports *p, bool remote)
{
    struct route *r = p->route;
    struct pw_impl_port **to = remote ? p->remote : p->local;
    // Let the desktop pick another output if this one has nowhere to play.
    if (!to[LEFT] || !to[RIGHT]) {
        if (r->devices[OUTPUT])
            pw_impl_node_destroy(r->devices[OUTPUT]);
        return true;
    }
    if (!r->devices[OUTPUT]) {
        // Adding the monitor ports wakes us again.
        r->devices[OUTPUT] = device(r, "ipkvm.output", "Audio/Sink", "[ FL FR ]");
        return r->devices[OUTPUT] != NULL;
    }
    return relink(r, LEFT, p->ours[LEFT], to[LEFT], !remote) &&
           relink(r, RIGHT, p->ours[RIGHT], to[RIGHT], !remote);
}

static void route(void *data, uint64_t count)
{
    struct route *r = data;
    struct ports p = { .route = r };
    pw_context_for_each_global(r->context, find_ports, &p);

    if (!r->devices[QUIET]) {
        r->devices[QUIET] = device(r, "ipkvm.quiet", "Audio/Filter", "[ MONO ]");
        if (!r->devices[QUIET])
            goto failed;
    }
    if (!r->devices[INPUT]) {
        r->devices[INPUT] = device(r, "ipkvm.input", "Audio/Source/Virtual", "[ MONO ]");
        if (!r->devices[INPUT])
            goto failed;
    }

    bool sound = false, voice = false;
    if (p.viewer) {
        const struct pw_properties *props = pw_impl_node_get_properties(p.viewer);
        const char *claim = pw_properties_get(props, "ipkvm.route");
        sound = spa_streq(claim, "both") || spa_streq(claim, "sound");
        voice = spa_streq(claim, "both") || spa_streq(claim, "microphone");
        if ((sound && (!p.remote[LEFT] || !p.remote[RIGHT])) || (voice && !p.remote[VOICE]))
            sound = voice = false;
    }
    if (!playback(&p, sound))
        goto failed;

    uint64_t viewer = voice ? pw_global_get_serial(pw_impl_node_get_global(p.viewer)) : 0;
    if (r->viewer && r->viewer != viewer) {
        // Only a new recording may hear the room. Moving a recording changes
        // the list of links, so start over after each move.
        int moved;
        do {
            moved = pw_context_for_each_global(r->context, silence, &p);
        } while (moved == 1);
        if (moved < 0)
            return;
    }
    r->viewer = viewer;
    if (!relink(r, VOICE, voice ? p.remote[VOICE] : p.local[VOICE], p.ours[VOICE], !voice))
        goto failed;
    return;

failed:
    // Remove the devices together with the switch. No empty sink survives.
    pw_log_error("Could not connect the jetkvm-desktop devices");
    pw_impl_module_schedule_destroy(r->module);
}

static void changed(void *data, struct pw_global *global)
{
    struct route *r = data;
    if (pw_global_is_type(global, PW_TYPE_INTERFACE_Port))
        pw_loop_signal_event(pw_context_get_main_loop(r->context), r->event);
}

static void removed(void *data, struct pw_global *global)
{
    struct route *r = data;
    void *object = pw_global_get_object(global);
    for (int i = 0; i < CHANNELS; i++)
        if (object == r->links[i]) {
            r->links[i] = NULL;
            pw_loop_signal_event(pw_context_get_main_loop(r->context), r->event);
        }
    for (int i = 0; i < DEVICES; i++)
        if (object == r->devices[i])
            r->devices[i] = NULL;
    changed(data, global);
}

static void destroy(void *data)
{
    struct route *r = data;
    spa_hook_remove(&r->lifetime);
    spa_hook_remove(&r->listener);
    pw_loop_destroy_source(pw_context_get_main_loop(r->context), r->event);
    for (int i = 0; i < DEVICES; i++)
        if (r->devices[i])
            pw_impl_node_destroy(r->devices[i]);
    pw_properties_free(r->settings);
    free(r);
}

int pipewire__module_init(struct pw_impl_module *module, const char *args)
{
    static const struct pw_impl_module_events lifetime = {
        PW_VERSION_IMPL_MODULE_EVENTS, .destroy = destroy,
    };
    static const struct pw_context_events events = {
        PW_VERSION_CONTEXT_EVENTS, .global_added = changed, .global_removed = removed,
    };
    if (!spa_streq(pw_get_headers_version(), pw_get_library_version()) || !args)
        return -ENOTSUP;
    struct route *r = calloc(1, sizeof(*r));
    if (!r)
        return -ENOMEM;
    r->module = module;
    r->context = pw_impl_module_get_context(module);
    r->settings = pw_properties_new_string(args);
    struct pw_loop *loop = pw_context_get_main_loop(r->context);
    r->event = pw_loop_add_event(loop, route, r);
    if (!r->settings || !r->event) {
        if (r->event)
            pw_loop_destroy_source(loop, r->event);
        pw_properties_free(r->settings);
        free(r);
        return -ENOMEM;
    }
    pw_impl_module_add_listener(module, &r->lifetime, &lifetime, r);
    pw_context_add_listener(r->context, &r->listener, &events, r);
    // Defer linking until WirePlumber finishes replacing the ports.
    pw_loop_signal_event(loop, r->event);
    return 0;
}
