#include "errno.h"
#include "fcntl.h"
#include "lwip/sockets.h"
#include "lwip/tcp.h"
#include "bridge.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif
#define PORT 37211

// Only a completed application close can leave bytes for lwIP to deliver.
// A failed generation must release any unsent/unacked pbufs at close, even
// when its peer is advertising a zero window.
void peer_close(int fd, bool drained)
{
    // lwIP needs blocking mode for a positive linger. Give accepted bytes
    // a bounded ACK interval after the application's FIFO drain.
    struct linger policy = {.l_onoff = 1, .l_linger = 0};
    if (drained && fcntl(fd, F_SETFL, 0) == 0) policy.l_linger = 2;
    setsockopt(fd, SOL_SOCKET, SO_LINGER, &policy, sizeof(policy));
    close(fd);
}

#if BRIDGE_AP
static int listen_fd = -1;
#endif

void network_suspend(void)
{
#if BRIDGE_AP
    if (listen_fd >= 0) {
        close(listen_fd);
        listen_fd = -1;
    }
#else
#endif
}

int peer_socket(void)
{
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(PORT)};
#if BRIDGE_AP
    if (listen_fd == -1) {
        listen_fd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        if (listen_fd < 0) return -1;
        int on = 1;
        setsockopt(listen_fd, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on));
        if (bind(listen_fd, (struct sockaddr *)&addr, sizeof(addr)) || listen(listen_fd, 1)
            || fcntl(listen_fd, F_SETFL, O_NONBLOCK) < 0) {
            close(listen_fd);
            listen_fd = -1;
            return -1;
        }
    }
    int peer = accept(listen_fd, NULL, NULL);
    if (peer < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
        close(listen_fd);
        listen_fd = -1;
    }
    return peer;
#else
    uint32_t gateway;
    if (!station_ready(&gateway)) return -1;
    addr.sin_addr.s_addr = gateway;
    int fd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (fd < 0 || fd >= FD_SETSIZE) {
        if (fd >= 0) peer_close(fd, false);
        return -1;
    }
    if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0) {
        peer_close(fd, false);
        return -1;
    }
    int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
    if (rc != 0) {
        if (errno != EINPROGRESS) {
            peer_close(fd, false);
            return -1;
        }
        fd_set wfds;
        FD_ZERO(&wfds);
        FD_SET(fd, &wfds);
        // lwIP ignores SO_SNDTIMEO on blocking connect(); bound handshake with select().
        struct timeval timeout = {.tv_sec = 2};
        rc = select(fd + 1, NULL, &wfds, NULL, &timeout);
        int so_err = 0;
        socklen_t err_len = sizeof(so_err);
        if (rc <= 0 || getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &err_len) || so_err != 0) {
            peer_close(fd, false);
            return -1;
        }
    }
    return fd;
#endif
}
