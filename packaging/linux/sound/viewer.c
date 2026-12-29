// One client node per connection. Its socket carries one 10 ms block at
// a time in each direction. Neither side waits for a late block.
#include <pipewire/pipewire.h>
#include <pipewire/filter.h>
#include <sys/socket.h>
#include <unistd.h>

enum { RATE = 48000, BLOCK = RATE / 100 };
static void *left, *right, *voice;
static struct {
    float sound[BLOCK][2];
    uint8_t voice_ready;
} packet;
static int16_t speech[BLOCK];
static unsigned frame, phase;

static void exchange(void)
{
    ssize_t size = recv(STDIN_FILENO, speech, sizeof(speech), MSG_DONTWAIT);
    if (size == 0)
        _exit(0);
    if (size > 0)
        alarm(4);
    if (size != sizeof(speech))
        memset(speech, 0, sizeof(speech));
    if (send(STDIN_FILENO, &packet, sizeof(packet.sound) + 1, MSG_DONTWAIT) < 0 && errno != EAGAIN)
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
    return pw_main_loop_run(loop);
}
