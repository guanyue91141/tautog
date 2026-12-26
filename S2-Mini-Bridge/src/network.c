#include "errno.h"
#include "fcntl.h"
#include "lwip/sockets.h"
#include "lwip/tcp.h"
#include "bridge.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif
#define PORT 37211
int peer_socket(void)
{
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(PORT)};
#if BRIDGE_AP
    static int server = -1;
    if (server == -1) {
        server = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        if (server < 0) return -1;
        int on = 1;
        setsockopt(server, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on));
        if (bind(server, (struct sockaddr *)&addr, sizeof(addr)) || listen(server, 1)
            || fcntl(server, F_SETFL, O_NONBLOCK) < 0) {
            close(server);
            server = -1;
            return -1;
        }
    }
    int peer = accept(server, NULL, NULL);
    if (peer < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
        close(server);
        server = -1;
    }
    return peer;
#else
    uint32_t gateway;
    if (!station_ready(&gateway)) return -1;
    addr.sin_addr.s_addr = gateway;
    int fd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (fd < 0 || fd >= FD_SETSIZE) {
        if (fd >= 0) close(fd);
        return -1;
    }
    if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0) {
        close(fd);
        return -1;
    }
    int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
    if (rc != 0) {
        if (errno != EINPROGRESS) {
            close(fd);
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
            close(fd);
            return -1;
        }
    }
    return fd;
#endif
}
