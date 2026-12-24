// rr: a tiny benchmark tool for the cost-of-metering runs, built static so it
// runs in any guest.
//
//   rr http IP PORT N     N sequential HTTP/1.1 keep-alive GETs of "/"; prints
//                         p50 p90 p99 p999 max mean (µs) and reconnects
//   rr rx PORT            accept one connection, read to EOF; prints bytes,
//                         seconds (first byte to EOF) and MB/s (10^6 B)
//   rr tx IP PORT BYTES   connect and send BYTES of zeros, then close
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static double now_us(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1e6 + t.tv_nsec / 1e3;
}

static int dial(const char *ip, int port) {
    int s = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
    inet_pton(AF_INET, ip, &a.sin_addr);
    setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    if (connect(s, (struct sockaddr *)&a, sizeof a) < 0) { perror("connect"); exit(1); }
    return s;
}

static int cmp(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

// One request/response; 0 if the server had closed the connection.
static int one_get(int s, char *buf, size_t cap) {
    static const char req[] = "GET / HTTP/1.1\r\nHost: bench\r\nUser-Agent: rr\r\n\r\n";
    if (write(s, req, sizeof req - 1) != (ssize_t)(sizeof req - 1)) return 0;
    size_t have = 0;
    long body = -1;
    char *end = NULL;
    for (;;) {
        ssize_t n = read(s, buf + have, cap - have - 1);
        if (n <= 0) return 0;
        have += n;
        buf[have] = 0;
        if (!end && (end = strstr(buf, "\r\n\r\n"))) {
            char *cl = strcasestr(buf, "content-length:");
            body = cl ? atol(cl + 15) : 0;
        }
        if (end && (long)(have - (end + 4 - buf)) >= body) return 1;
        if (have >= cap - 1) return 0;
    }
}

static int do_http(const char *ip, int port, int n) {
    char buf[65536];
    double *lat = malloc(sizeof(double) * n), sum = 0;
    int s = dial(ip, port), reconnects = 0;
    for (int i = 0; i < n; i++) {
        double t0 = now_us();
        while (!one_get(s, buf, sizeof buf)) {
            close(s);
            s = dial(ip, port);
            reconnects++;
        }
        lat[i] = now_us() - t0;
        sum += lat[i];
    }
    qsort(lat, n, sizeof *lat, cmp);
#define P(q) lat[(int)((n - 1) * (q))]
    printf("requests %d p50 %.1f p90 %.1f p99 %.1f p999 %.1f max %.1f mean %.1f us reconnects %d\n",
           n, P(0.50), P(0.90), P(0.99), P(0.999), lat[n - 1], sum / n, reconnects);
    return 0;
}

static int do_rx(int port) {
    int l = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port), .sin_addr.s_addr = INADDR_ANY};
    if (bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 1) < 0) { perror("listen"); return 1; }
    int s = accept(l, NULL, NULL);
    static char buf[1 << 20];
    long long total = 0;
    double t0 = 0;
    ssize_t n;
    while ((n = read(s, buf, sizeof buf)) > 0) {
        if (!total) t0 = now_us();
        total += n;
    }
    double secs = (now_us() - t0) / 1e6;
    printf("bytes %lld seconds %.4f MBps %.1f\n", total, secs, total / secs / 1e6);
    return 0;
}

static int do_tx(const char *ip, int port, long long bytes) {
    int s = dial(ip, port);
    static char buf[1 << 20];
    while (bytes > 0) {
        ssize_t n = write(s, buf, bytes < (long long)sizeof buf ? (size_t)bytes : sizeof buf);
        if (n <= 0) { perror("write"); return 1; }
        bytes -= n;
    }
    shutdown(s, SHUT_WR);
    while (read(s, buf, sizeof buf) > 0) {}
    close(s);
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 5 && !strcmp(argv[1], "http")) return do_http(argv[2], atoi(argv[3]), atoi(argv[4]));
    if (argc == 3 && !strcmp(argv[1], "rx")) return do_rx(atoi(argv[2]));
    if (argc == 5 && !strcmp(argv[1], "tx")) return do_tx(argv[2], atoi(argv[3]), atoll(argv[4]));
    fprintf(stderr, "usage: rr http IP PORT N | rr rx PORT | rr tx IP PORT BYTES\n");
    return 2;
}
