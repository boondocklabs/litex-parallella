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

static int submit_read(int fd, uint32_t slot, uint32_t bytes, volatile uint32_t *dma0config)
{
    uint32_t request[] = {slot, bytes};
    if (!dma0config)
        return ioctl(fd, _IOW('E', 5, uint32_t[2]), request);
    if (ioctl(fd, _IOW('E', 7, uint32_t[2]), request))
        return -1;
    *dma0config = (0x1000u << 16) | 8;
    __asm__ volatile("dsb sy" ::: "memory");
    return 0;
}

static int wait_read(int fd, uint32_t slot)
{
    return ioctl(fd, _IOW('E', 6, uint32_t), &slot);
}

int main(int argc, char **argv)
{
    if (argc > 2 || (argc == 2 && strcmp(argv[1], "--single") && strcmp(argv[1], "--push"))) {
        fprintf(stderr, "Usage: %s [--single | --push]\n", argv[0]);
        return 1;
    }
    int push = argc == 2 && !strcmp(argv[1], "--push");
    int double_buffer = argc == 1 || push;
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
    volatile uint32_t *core = map_mmio(fd, 0x808f0000, 4096);
    if ((core[0x704 / 4] & 0xfff) != 0x808 || (core[0x404 / 4] & 1)) {
        fprintf(stderr, "Expected idle core 0x808\n");
        return 1;
    }
    volatile uint32_t *sram = map_mmio(fd, 0x80804000, MAX_BYTES);
    volatile uint32_t *descriptor = NULL;
    volatile uint32_t *dma0config = NULL;
    uint32_t saved[6];
    if (push) {
        dma0config = core + 0x500 / 4;
        if ((core[0x51c / 4] & 15) || (core[0x53c / 4] & 15)) {
            fputs("Expected idle Epiphany DMA channels.\n", stderr);
            return 1;
        }
        descriptor = map_mmio(fd, 0x80801000, 4096);
        for (size_t i = 0; i < 6; i++)
            saved[i] = descriptor[i];
    }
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
    const uint32_t *view[2] = {NULL, NULL};
    for (int slot = 0; slot < 1 + double_buffer; slot++) {
        void *mapping = mmap(NULL, MAX_BYTES, PROT_READ, MAP_SHARED, dma,
                             (off_t)(slot + 1) * MAX_BYTES);
        if (mapping == MAP_FAILED) {
            perror("mmap cached DMA buffer");
            return 1;
        }
        view[slot] = mapping;
        errno = 0;
        if (mprotect(mapping, MAX_BYTES, PROT_READ | PROT_WRITE) != -1 || errno != EACCES) {
            fputs("Cached DMA mapping did not enforce read-only access.\n", stderr);
            return 1;
        }
    }
    for (size_t i = 0; i < MAX_BYTES / 4; i++)
        original[i] = sram[i];

    setvbuf(stdout, NULL, _IOLBF, 0);
    puts("bytes,round,host_read_MBps");
    int pending = -1;
    for (size_t s = 0; s < sizeof(sizes) / sizeof(sizes[0]); s++) {
        size_t bytes = sizes[s], words = bytes / 4, passes = BYTES_PER_ROUND / bytes;
        if (push) {
            descriptor[0] = 0x63;  // Enabled, master, 64-bit.
            descriptor[1] = 0x00080008;
            descriptor[2] = 0x00010000 | (bytes / 8);
            descriptor[3] = 0x00080008;
            descriptor[4] = 0x4000;  // Local source on core 0x808.
            descriptor[5] = 0x8e000000;
            __asm__ volatile("dsb sy" ::: "memory");
            if (descriptor[5] != 0x8e000000) {
                failed = 1;
                goto restore;
            }
        }
        for (unsigned round = 0; round < ROUNDS; round++) {
            // Change the entire source each round so stale cache lines fail.
            for (size_t i = 0; i < words; i++)
                stage[i] = pattern(i, round + s * ROUNDS);
            __asm__ volatile("dsb sy" ::: "memory");
            if (transfer(dma, bytes, 1) || sram[words - 1] != stage[words - 1]) {
                fputs("Failed to prepare Epiphany SRAM.\n", stderr);
                failed = 1;
                goto restore;
            }

            uint64_t start = ns();
            for (size_t pass = 0; pass < passes; pass++) {
                uint32_t slot = double_buffer ? pass % 2 : 0;
                if (pending < 0) {
                    if (submit_read(dma, slot, bytes, dma0config)) {
                        perror("submit read");
                        failed = 1;
                        goto restore;
                    }
                    pending = slot;
                }
                int result = wait_read(dma, slot);
                pending = -1;
                if (result) {
                    perror("wait read");
                    failed = 1;
                    goto restore;
                }
                if (double_buffer && pass + 1 < passes) {
                    if (submit_read(dma, slot ^ 1, bytes, dma0config)) {
                        perror("submit next read");
                        failed = 1;
                        goto restore;
                    }
                    pending = slot ^ 1;
                }
                for (size_t i = 0; i < words; i++) {
                    if (view[slot][i] != pattern(i, round + s * ROUNDS)) {
                        fprintf(stderr, "Verification failed at slot %u word %zu\n", slot, i);
                        failed = 1;
                        goto restore;
                    }
                }
            }
            printf("%zu,%u,%.3f\n", bytes, round + 1,
                   BYTES_PER_ROUND * 1000.0 / (ns() - start));
        }
    }

restore:
    if (pending >= 0 && wait_read(dma, pending)) {
        perror("drain pending read");
        failed = 1;
    }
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
    if (push) {
        if (core[0x51c / 4] & 15) {
            fputs("Epiphany DMA still active.\n", stderr);
            return 1;
        }
        for (size_t i = 0; i < 6; i++)
            descriptor[i] = saved[i];
        __asm__ volatile("dsb sy" ::: "memory");
        for (size_t i = 0; i < 6; i++)
            if (descriptor[i] != saved[i])
                return 1;
        puts("Descriptor SRAM restored and verified.");
    }
    puts("Original 16 KiB restored and verified.");
    return failed;
}
