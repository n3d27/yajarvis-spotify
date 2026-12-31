// ALSA output for Soloist on Android. The Android process supplies the clock.
// A bounded socket keeps the writer within a few periods of the speaker.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#if __has_include(<alsa/pcm_external.h>)
#include <alsa/asoundlib.h>
#include <alsa/pcm_external.h>
#else
typedef struct _snd_pcm snd_pcm_t;
typedef struct _snd_config snd_config_t;
typedef struct _snd_output snd_output_t;
typedef struct _snd_pcm_hw_params snd_pcm_hw_params_t;
typedef struct _snd_pcm_sw_params snd_pcm_sw_params_t;
typedef struct snd_pcm_chmap snd_pcm_chmap_t;
typedef struct snd_pcm_chmap_query snd_pcm_chmap_query_t;
typedef unsigned long snd_pcm_uframes_t;
typedef long snd_pcm_sframes_t;
typedef enum { SND_PCM_STREAM_PLAYBACK = 0, SND_PCM_STREAM_CAPTURE = 1 } snd_pcm_stream_t;
typedef enum { SND_PCM_ACCESS_MMAP_INTERLEAVED = 0, SND_PCM_ACCESS_RW_INTERLEAVED = 3 } snd_pcm_access_t;
typedef enum { SND_PCM_FORMAT_S16_LE = 2 } snd_pcm_format_t;
typedef enum { SND_PCM_STATE_OPEN = 0 } snd_pcm_state_t;
typedef struct {
    void *addr;
    unsigned int first;
    unsigned int step;
} snd_pcm_channel_area_t;
enum {
    SND_PCM_IOPLUG_HW_ACCESS = 0,
    SND_PCM_IOPLUG_HW_FORMAT = 1,
    SND_PCM_IOPLUG_HW_CHANNELS = 2,
    SND_PCM_IOPLUG_HW_RATE = 3,
    SND_PCM_IOPLUG_HW_PERIOD_BYTES = 4,
    SND_PCM_IOPLUG_HW_BUFFER_BYTES = 5,
    SND_PCM_IOPLUG_HW_PERIODS = 6,
};
#define SND_PCM_IOPLUG_FLAG_BOUNDARY_WA (1U << 2)
#define SND_PCM_IOPLUG_VERSION ((1U << 16) | (0U << 8) | 2U)
typedef struct snd_pcm_ioplug snd_pcm_ioplug_t;
typedef struct snd_pcm_ioplug_callback {
    int (*start)(snd_pcm_ioplug_t *io);
    int (*stop)(snd_pcm_ioplug_t *io);
    snd_pcm_sframes_t (*pointer)(snd_pcm_ioplug_t *io);
    snd_pcm_sframes_t (*transfer)(snd_pcm_ioplug_t *io, const snd_pcm_channel_area_t *areas,
                                  snd_pcm_uframes_t offset, snd_pcm_uframes_t size);
    int (*close)(snd_pcm_ioplug_t *io);
    int (*hw_params)(snd_pcm_ioplug_t *io, snd_pcm_hw_params_t *params);
    int (*hw_free)(snd_pcm_ioplug_t *io);
    int (*sw_params)(snd_pcm_ioplug_t *io, snd_pcm_sw_params_t *params);
    int (*prepare)(snd_pcm_ioplug_t *io);
    int (*drain)(snd_pcm_ioplug_t *io);
    int (*pause)(snd_pcm_ioplug_t *io, int enable);
    int (*resume)(snd_pcm_ioplug_t *io);
    int (*poll_descriptors_count)(snd_pcm_ioplug_t *io);
    int (*poll_descriptors)(snd_pcm_ioplug_t *io, struct pollfd *pfd, unsigned int space);
    int (*poll_revents)(snd_pcm_ioplug_t *io, struct pollfd *pfd, unsigned int nfds, unsigned short *revents);
    void (*dump)(snd_pcm_ioplug_t *io, snd_output_t *out);
    int (*delay)(snd_pcm_ioplug_t *io, snd_pcm_sframes_t *delayp);
    snd_pcm_chmap_query_t **(*query_chmaps)(snd_pcm_ioplug_t *io);
    snd_pcm_chmap_t *(*get_chmap)(snd_pcm_ioplug_t *io);
    int (*set_chmap)(snd_pcm_ioplug_t *io, const snd_pcm_chmap_t *map);
} snd_pcm_ioplug_callback_t;
struct snd_pcm_ioplug {
    unsigned int version;
    const char *name;
    unsigned int flags;
    int poll_fd;
    unsigned int poll_events;
    unsigned int mmap_rw;
    const snd_pcm_ioplug_callback_t *callback;
    void *private_data;
    snd_pcm_t *pcm;
    snd_pcm_stream_t stream;
    snd_pcm_state_t state;
    volatile snd_pcm_uframes_t appl_ptr;
    volatile snd_pcm_uframes_t hw_ptr;
    int nonblock;
    snd_pcm_access_t access;
    snd_pcm_format_t format;
    unsigned int channels;
    unsigned int rate;
    snd_pcm_uframes_t period_size;
    snd_pcm_uframes_t buffer_size;
};
int snd_pcm_ioplug_create(snd_pcm_ioplug_t *io, const char *name, snd_pcm_stream_t stream, int mode);
int snd_pcm_ioplug_delete(snd_pcm_ioplug_t *io);
int snd_pcm_ioplug_set_param_minmax(snd_pcm_ioplug_t *io, int type, unsigned int min, unsigned int max);
int snd_pcm_ioplug_set_param_list(snd_pcm_ioplug_t *io, int type, unsigned int num_list, const unsigned int *list);
#define SND_PCM_PLUGIN_DEFINE_FUNC(plugin) \
    int _snd_pcm_##plugin##_open(snd_pcm_t **pcmp, const char *name, \
                                 snd_config_t *root, snd_config_t *conf, \
                                 snd_pcm_stream_t stream, int mode)
#define SND_PCM_PLUGIN_SYMBOL(plugin) char __snd_pcm_##plugin##_open_dlsym_pcm_001
#endif

struct output {
    snd_pcm_ioplug_t io;
    pid_t pid;
    int relay_mode;
    char sock_path[sizeof(((struct sockaddr_un *)0)->sun_path)];
};

static int start_stop(snd_pcm_ioplug_t *io) {
    (void)io;
    return 0;
}

static int connect_relay_fd(const char *sock_path) {
    if (!sock_path || sock_path[0] != '/') return -EINVAL;
    struct sockaddr_un addr;
    size_t len = strlen(sock_path);
    if (len >= sizeof(addr.sun_path)) return -ENAMETOOLONG;
    int s = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (s < 0) return -errno;
    int bytes = 4096;
    struct timeval limit = {.tv_sec = 2};
    setsockopt(s, SOL_SOCKET, SO_SNDBUF, &bytes, sizeof(bytes));
    if (setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &limit, sizeof(limit)) < 0) {
        int e = errno;
        close(s);
        return -e;
    }
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, sock_path, len + 1);
    if (connect(s, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        int e = errno;
        close(s);
        return -e;
    }
    return s;
}

static int stop_stream(snd_pcm_ioplug_t *io) {
    struct output *out = io->private_data;
    if (!out->relay_mode || io->poll_fd < 0) return 0;
    // apulse calls snd_pcm_drop() on pa_stream_flush() (for example on seek).
    // Replacing the socket atomically sends EOF on the old stream and opens a fresh one.
    int fresh = connect_relay_fd(out->sock_path);
    if (fresh >= 0) {
        (void)dup3(fresh, io->poll_fd, O_CLOEXEC);
        close(fresh);
    }
    return 0;
}

static snd_pcm_sframes_t position(snd_pcm_ioplug_t *io) {
    // A primed stream may write a whole buffer before the next poll. Modulo
    // buffer_size would make that look like zero progress and stall ALSA.
    return (snd_pcm_sframes_t)io->appl_ptr;
}

static snd_pcm_sframes_t transfer(snd_pcm_ioplug_t *io, const snd_pcm_channel_area_t *areas,
                                 snd_pcm_uframes_t offset, snd_pcm_uframes_t size) {
    const unsigned frame = io->channels * sizeof(int16_t);
    if (areas[0].step != frame * 8 || areas[0].first % 8) return -EINVAL;
    const unsigned char *p = areas[0].addr;
    p += areas[0].first / 8 + frame * offset;
    size_t count = size * frame;
    size_t sent = 0;
    while (sent < count) {
        size_t chunk = count - sent;
        if (chunk > 4096) chunk = 4096;
        ssize_t n = send(io->poll_fd, p + sent, chunk, MSG_NOSIGNAL);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -EIO;
        sent += (size_t)n;
    }
    return size;
}

static int finish(snd_pcm_ioplug_t *io) {
    struct output *out = io->private_data;
    if (io->poll_fd >= 0) close(io->poll_fd);
    // Allow the sink to drain. Only reap the child we created.
    if (out->pid > 0) {
        for (int i = 0; i < 80; ++i) {
            int rc = waitpid(out->pid, NULL, WNOHANG);
            if (rc == out->pid || (rc < 0 && errno != EINTR)) break;
            if (i == 60) kill(out->pid, SIGTERM);
            usleep(10000);
        }
        if (waitpid(out->pid, NULL, WNOHANG) == 0) {
            kill(out->pid, SIGKILL);
            while (waitpid(out->pid, NULL, 0) < 0 && errno == EINTR) {}
        }
    }
    free(out);
    return 0;
}

static const snd_pcm_ioplug_callback_t callbacks = {
    .start = start_stop, .stop = stop_stream, .pointer = position, .transfer = transfer, .close = finish,
};

static int launch(struct output *out, char *path, int mono) {
    char *stereo_args[] = {path, "--rate", "48000", "--channels", "2", "--chunk", "512", "--buffer-bursts", "2", NULL};
    char *mono_args[] = {path, "48000", NULL};
    char *env[] = {"PATH=/system/bin:/vendor/bin", "ANDROID_ROOT=/system", "ANDROID_DATA=/data", NULL};
    int fd[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, fd) < 0) return -errno;
    int bytes = 8192;
    struct timeval limit = {.tv_sec = 2};
    setsockopt(fd[0], SOL_SOCKET, SO_SNDBUF, &bytes, sizeof(bytes));
    if (setsockopt(fd[0], SOL_SOCKET, SO_SNDTIMEO, &limit, sizeof(limit)) < 0) {
        int e = errno;
        close(fd[0]); close(fd[1]);
        return -e;
    }
    posix_spawn_file_actions_t actions;
    int rc = posix_spawn_file_actions_init(&actions);
    if (!rc) {
        rc = posix_spawn_file_actions_adddup2(&actions, fd[1], STDIN_FILENO);
        if (!rc) rc = posix_spawn_file_actions_addclosefrom_np(&actions, 3);
        if (!rc) rc = posix_spawn(&out->pid, path, &actions, NULL, mono ? mono_args : stereo_args, env);
        posix_spawn_file_actions_destroy(&actions);
    }
    close(fd[1]);
    if (rc) { close(fd[0]); return -rc; }
    out->io.poll_fd = fd[0];
    return 0;
}

SND_PCM_PLUGIN_DEFINE_FUNC(jarvis) {
    (void)root; (void)conf;
    if (stream != SND_PCM_STREAM_PLAYBACK) return -EINVAL;
    char *relay = getenv("JARVIS_ANDROID_RELAY_SOCK");
    char *path = getenv("JARVIS_ANDROID_SINK");
    int mono = 0;
    struct output *out = calloc(1, sizeof(*out));
    if (!out) return -ENOMEM;
    snd_pcm_ioplug_t *io = &out->io;
    io->version = SND_PCM_IOPLUG_VERSION;
    io->flags = SND_PCM_IOPLUG_FLAG_BOUNDARY_WA;
    io->name = "YaJarvis Android";
    io->callback = &callbacks;
    io->private_data = out;
    io->poll_events = POLLOUT;
    io->poll_fd = -1;
    int rc;
    if (relay && *relay == '/') {
        size_t len = strlen(relay);
        if (len >= sizeof(out->sock_path)) { free(out); return -ENAMETOOLONG; }
        out->relay_mode = 1;
        memcpy(out->sock_path, relay, len + 1);
        rc = connect_relay_fd(out->sock_path);
        if (rc < 0) { free(out); return rc; }
        io->poll_fd = rc;
    } else {
        if (!path || *path != '/') { free(out); return -EINVAL; }
        mono = strcmp(strrchr(path, '/') + 1, "mini1-pcm") == 0;
        rc = launch(out, path, mono);
        if (rc < 0) { free(out); return rc; }
    }
    rc = snd_pcm_ioplug_create(io, name, stream, mode);
    if (rc < 0) { finish(io); return rc; }
    unsigned access[] = {SND_PCM_ACCESS_RW_INTERLEAVED, SND_PCM_ACCESS_MMAP_INTERLEAVED}, format = SND_PCM_FORMAT_S16_LE;
    unsigned channels = mono ? 1 : 2;
    if ((rc = snd_pcm_ioplug_set_param_list(io, SND_PCM_IOPLUG_HW_ACCESS, 2, access)) < 0 ||
        (rc = snd_pcm_ioplug_set_param_list(io, SND_PCM_IOPLUG_HW_FORMAT, 1, &format)) < 0 ||
        (rc = snd_pcm_ioplug_set_param_minmax(io, SND_PCM_IOPLUG_HW_CHANNELS, channels, channels)) < 0 ||
        (rc = snd_pcm_ioplug_set_param_minmax(io, SND_PCM_IOPLUG_HW_RATE, 48000, 48000)) < 0 ||
        (rc = snd_pcm_ioplug_set_param_minmax(io, SND_PCM_IOPLUG_HW_PERIOD_BYTES, 256, 4096)) < 0 ||
        (rc = snd_pcm_ioplug_set_param_minmax(io, SND_PCM_IOPLUG_HW_PERIODS, 2, 3)) < 0) {
        snd_pcm_ioplug_delete(io);
        return rc;
    }
    *pcmp = io->pcm;
    return 0;
}
SND_PCM_PLUGIN_SYMBOL(jarvis);
