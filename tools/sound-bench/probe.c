#include <pipewire/pipewire.h>
#include <pipewire/filter.h>
#include <unistd.h>

static void *play, *mic, *voice, *inputs[4];
static int channels, frame;

static void process(void *data, struct spa_io_position *position)
{
    int n = position->clock.duration;
    // The sample number fits exactly in a float for the whole run.
    // Its sign tells playback from the local microphone.
    if (play) {
        float *out = pw_filter_get_dsp_buffer(play, n);
        float *in = pw_filter_get_dsp_buffer(mic, n);
        for (int i = 0; i < n; i++) {
            float sample = ++frame / 4194304.f;
            if (out)
                out[i] = sample;
            if (in)
                in[i] = -sample;
        }
        return;
    }
    if (voice) {
        float *out = pw_filter_get_dsp_buffer(voice, n);
        if (out)
            for (int i = 0; i < n; i++)
                out[i] = -0.5f;
    }

    int samples[n][channels];
    for (int c = 0; c < channels; c++) {
        float *in = pw_filter_get_dsp_buffer(inputs[c], n);
        for (int i = 0; i < n; i++)
            samples[i][c] = in ? in[i] * 4194304.f : 0;
    }
    if (write(STDOUT_FILENO, samples, sizeof(samples)) != sizeof(samples))
        exit(1);
}

static void *port(struct pw_filter *filter, enum pw_direction direction, const char *name)
{
    return pw_filter_add_port(filter, direction, PW_FILTER_PORT_FLAG_MAP_BUFFERS, 1,
        pw_properties_new(PW_KEY_PORT_NAME, name,
            PW_KEY_FORMAT_DSP, "32 bit float mono audio", NULL), NULL, 0);
}

int main(int argc, char **argv)
{
    pw_init(&argc, &argv);
    struct pw_main_loop *loop = pw_main_loop_new(NULL);
    const struct pw_filter_events events = { PW_VERSION_FILTER_EVENTS, .process = process };
    struct pw_filter *filter = pw_filter_new_simple(pw_main_loop_get_loop(loop), argv[1],
        pw_properties_new(PW_KEY_NODE_NAME, spa_streq(argv[1], "viewer") ? "ipkvm.viewer" : argv[1],
            "ipkvm.route", "both", NULL), &events, NULL);
    if (spa_streq(argv[1], "source")) {
        play = port(filter, PW_DIRECTION_OUTPUT, "play");
        mic = port(filter, PW_DIRECTION_OUTPUT, "mic");
    } else if (spa_streq(argv[1], "viewer")) {
        inputs[channels++] = port(filter, PW_DIRECTION_INPUT, "left");
        port(filter, PW_DIRECTION_INPUT, "right");
        if (argc == 2)
            voice = port(filter, PW_DIRECTION_OUTPUT, "voice");
    } else {
        inputs[channels++] = port(filter, PW_DIRECTION_INPUT, "direct");
        inputs[channels++] = port(filter, PW_DIRECTION_INPUT, "local");
        inputs[channels++] = port(filter, PW_DIRECTION_INPUT, "real");
        inputs[channels++] = port(filter, PW_DIRECTION_INPUT, "call");
    }
    if (pw_filter_connect(filter, PW_FILTER_FLAG_RT_PROCESS, NULL, 0) < 0)
        return 1;
    return pw_main_loop_run(loop);
}
