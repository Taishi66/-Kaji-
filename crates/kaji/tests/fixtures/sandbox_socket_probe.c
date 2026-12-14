#include <arpa/inet.h>
#include <errno.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    int local = strcmp(argv[1], "unix") == 0 || strcmp(argv[1], "abstract") == 0;
    int udp = strcmp(argv[1], "udp") == 0;
    puts("socket-probe-started");
    int fd = socket(local ? AF_UNIX : AF_INET, udp ? SOCK_DGRAM : SOCK_STREAM, 0);
    if (fd < 0) { perror("socket"); return 1; }
    int result;
    if (local) {
        struct sockaddr_un address = { .sun_family = AF_UNIX };
        int abstract = strcmp(argv[1], "abstract") == 0;
        size_t length = strlen(argv[2]);
        if (length + abstract >= sizeof(address.sun_path)) return 2;
        memcpy(address.sun_path + abstract, argv[2], length + 1);
        socklen_t size = abstract ? offsetof(struct sockaddr_un, sun_path) + 1 + length : sizeof(address);
        result = connect(fd, (struct sockaddr *)&address, size);
    } else {
        struct sockaddr_in address = { .sin_family = AF_INET, .sin_port = htons(atoi(argv[2])) };
        inet_pton(AF_INET, "127.0.0.1", &address.sin_addr);
        result = connect(fd, (struct sockaddr *)&address, sizeof(address));
        if (result == 0 && udp) result = send(fd, "p", 1, 0) == 1 ? 0 : -1;
    }
    if (result != 0) perror("connect");
    close(fd);
    return result == 0 ? 0 : 1;
}
