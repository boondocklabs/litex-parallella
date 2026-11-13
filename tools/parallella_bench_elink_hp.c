#define _FILE_OFFSET_BITS 64
#define _POSIX_C_SOURCE 200809L
#include <fcntl.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

enum { MAX_BYTES = 16384, ROUNDS = 9, BYTES_PER_ROUND = 1048576 };

static volatile uint32_t *map_mmio(int fd, off_t address, size_t length)
{
    void *map = mmap(NULL, length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, address);
    if (map == MAP_FAILED) {
        perror("mmap");
        exit(1);
    }
    return map;
}

static uint64_t ns(void)
{
    struct timespec time;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &time)) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)time.tv_sec * 1000000000 + time.tv_nsec;
}

static uint32_t pattern(size_t i, unsigned pass)
{
    return UINT32_C(0xa5c35a96) ^ (uint32_t)i ^ ((uint32_t)pass << 24);
}

static int transfer(int fd, uint32_t bytes, int to_core)
{
    unsigned long cmd = to_core ? _IOW('E', 1, uint32_t) : _IOW('E', 2, uint32_t);
    return ioctl(fd, cmd, &bytes);
}

static int read_cached(int fd, uint32_t bytes, uint32_t *out)
{
    uint32_t request[2] = {bytes, (uint32_t)(uintptr_t)out};
    return ioctl(fd, _IOW('E', 3, uint32_t[2]), request);
}

int main(int argc, char **argv)
{
    if (argc > 2 || (argc == 2 && strcmp(argv[1], "--coherent") && strcmp(argv[1], "--copy"))) {
        fprintf(stderr, "Usage: %s [--coherent | --copy]\n", argv[0]);
        return 1;
    }
    int mapped = argc == 1;
    int cached = !mapped && !strcmp(argv[1], "--copy");
    uint32_t output[MAX_BYTES / 4];
    const size_t sizes[] = {256, 4096, 16384};
    uint32_t original[MAX_BYTES / 4];
    int failed = 0;
    int fd = open("/dev/mem", O_RDWR | O_SYNC);
    if (fd < 0) {
        perror("/dev/mem");
        return 1;
    }
    volatile uint32_t *csr = map_mmio(fd, 0x40000000, 4096);
    if (csr[0] != 0x4c545850 || (csr[2] & 3) != 3) {
        fprintf(stderr, "LiteX eLink is inactive\n");
        return 1;
    }
    const volatile uint32_t *core = map_mmio(fd, 0x808f0000, 4096);
    if ((core[0x704 / 4] & 0xfff) != 0x808 || (core[0x404 / 4] & 1)) {
        fprintf(stderr, "Expected idle core 0x808\n");
        return 1;
    }
    volatile uint32_t *sram = map_mmio(fd, 0x80804000, MAX_BYTES);
    int dma = open("/dev/parallella-elink-hp", O_RDWR);
    if (dma < 0) {
        perror("open DMA device");
        return 1;
    }
    uint32_t *stage = mmap(NULL, MAX_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, dma, 0);
    if (stage == MAP_FAILED) {
        perror("mmap coherent buffer");
        return 1;
    }
    const uint32_t *view = NULL;
    if (mapped) {
        void *mapping = mmap(NULL, MAX_BYTES, PROT_READ, MAP_SHARED, dma, MAX_BYTES);
        if (mapping == MAP_FAILED) {
            perror("mmap cached DMA buffer");
            return 1;
        }
        view = mapping;
        errno = 0;
        if (mprotect(mapping, MAX_BYTES, PROT_READ | PROT_WRITE) != -1 || errno != EACCES) {
            fputs("Cached DMA mapping did not enforce read-only access.\n", stderr);
            return 1;
        }
    }
    for (size_t i = 0; i < MAX_BYTES / 4; i++)
        original[i] = sram[i];

    setvbuf(stdout, NULL, _IOLBF, 0);
    puts("bytes,round,dma_write_MBps,read_ioctl_MBps,host_write_MBps,host_read_MBps,verify_us_per_block");
    for (size_t s = 0; s < sizeof(sizes) / sizeof(sizes[0]); s++) {
        size_t bytes = sizes[s], words = bytes / 4, passes = BYTES_PER_ROUND / bytes;
        for (unsigned round = 0; round < ROUNDS; round++) {
            if (mapped) {
                uint32_t count = bytes;
                if (ioctl(dma, _IOW('E', 4, uint32_t), &count)) {
                    perror("DMA warmup");
                    failed = 1;
                    goto restore;
                }
            }
            uint64_t write_ns = 0, read_ns = 0, host_write_ns = 0, host_read_ns = 0, verify_ns = 0;
            for (size_t pass = 0; pass < passes; pass++) {
                uint64_t host_start = ns();
                for (size_t i = 0; i < words; i++)
                    stage[i] = pattern(i, round + pass);
                __asm__ volatile("dsb sy" ::: "memory");
                uint64_t start = ns();
                if (transfer(dma, bytes, 1)) {
                    perror("DMA write");
                    failed = 1;
                    goto restore;
                }
                uint64_t end = ns();
                write_ns += end - start;
                host_write_ns += end - host_start;
                // Clear staging RAM so an incomplete read cannot pass.
                uint32_t *received = cached ? output : stage;
                if (!mapped)
                    for (size_t i = 0; i < words; i++)
                        received[i] = ~pattern(i, round + pass);
                __asm__ volatile("dsb sy" ::: "memory");
                start = ns();
                uint32_t count = bytes;
                int result = mapped ? ioctl(dma, _IOW('E', 4, uint32_t), &count)
                    : cached ? read_cached(dma, bytes, output) : transfer(dma, bytes, 0);
                if (result) {
                    perror("DMA read");
                    failed = 1;
                    goto restore;
                }
                end = ns();
                read_ns += end - start;
                for (size_t i = 0; i < words; i++) {
                    if ((mapped ? view[i] : received[i]) != pattern(i, round + pass)) {
                        fprintf(stderr, "Verification failed at word %zu\n", i);
                        failed = 1;
                        goto restore;
                    }
                }
                uint64_t verified = ns();
                host_read_ns += verified - start;
                verify_ns += verified - end;
            }
            for (size_t i = 0; i < words; i++) {
                uint32_t want = pattern(i, round + passes - 1);
                if (sram[i] != want) {
                    fprintf(stderr, "Independent SRAM verification failed at word %zu\n", i);
                    failed = 1;
                    goto restore;
                }
            }
            printf("%zu,%u,%.3f,%.3f,%.3f,%.3f,%.3f\n", bytes, round + 1,
                   BYTES_PER_ROUND * 1000.0 / write_ns,
                   BYTES_PER_ROUND * 1000.0 / read_ns,
                   BYTES_PER_ROUND * 1000.0 / host_write_ns,
                   BYTES_PER_ROUND * 1000.0 / host_read_ns,
                   verify_ns / (1000.0 * passes));
        }
    }

restore:
    if (csr[6] & 1) {
        fputs("DMA still busy; avoid concurrent SRAM access.\n", stderr);
        return 1;
    }
    for (size_t i = 0; i < MAX_BYTES / 4; i++)
        sram[i] = original[i];
    __asm__ volatile("dsb sy" ::: "memory");
    for (size_t i = 0; i < MAX_BYTES / 4; i++) {
        if (sram[i] != original[i]) {
            fprintf(stderr, "SRAM restoration failed at word %zu\n", i);
            return 1;
        }
    }
    puts("Original 16 KiB restored and verified.");
    return failed;
}
