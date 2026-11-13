#define _FILE_OFFSET_BITS 64
#define _POSIX_C_SOURCE 200809L
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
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

static int transfer(volatile uint32_t *csr, size_t words, int to_core)
{
    csr[5] = words;
    csr[4] = to_core ? 3 : 1;
    uint64_t deadline = ns() + 2000000000;
    for (;;) {
        uint32_t state = csr[6];
        if (state & 2)
            return -1;
        if (state & 4)
            return 0;
        if (ns() >= deadline)
            return -1;
    }
}

int main(void)
{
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
    volatile uint32_t *stage = map_mmio(fd, 0x40004000, MAX_BYTES);
    for (size_t i = 0; i < MAX_BYTES / 4; i++)
        original[i] = sram[i];

    setvbuf(stdout, NULL, _IOLBF, 0);
    puts("bytes,round,dma_write_MBps,dma_read_MBps,host_write_MBps,host_read_MBps");
    for (size_t s = 0; s < sizeof(sizes) / sizeof(sizes[0]); s++) {
        size_t bytes = sizes[s], words = bytes / 4, passes = BYTES_PER_ROUND / bytes;
        for (unsigned round = 0; round < ROUNDS; round++) {
            uint64_t write_ns = 0, read_ns = 0, host_write_ns = 0, host_read_ns = 0;
            for (size_t pass = 0; pass < passes; pass++) {
                uint64_t host_start = ns();
                for (size_t i = 0; i < words; i++)
                    stage[i] = pattern(i, round + pass);
                __asm__ volatile("dsb sy" ::: "memory");
                uint64_t start = ns();
                if (transfer(csr, words, 1)) {
                    fprintf(stderr, "DMA write failed, status %#x\n", csr[6]);
                    failed = 1;
                    goto restore;
                }
                uint64_t end = ns();
                write_ns += end - start;
                host_write_ns += end - host_start;
                // Clear staging RAM so an incomplete read cannot pass.
                for (size_t i = 0; i < words; i++)
                    stage[i] = ~pattern(i, round + pass);
                __asm__ volatile("dsb sy" ::: "memory");
                start = ns();
                if (transfer(csr, words, 0)) {
                    fprintf(stderr, "DMA read failed, status %#x\n", csr[6]);
                    failed = 1;
                    goto restore;
                }
                read_ns += ns() - start;
                for (size_t i = 0; i < words; i++) {
                    if (stage[i] != pattern(i, round + pass)) {
                        fprintf(stderr, "Verification failed at word %zu\n", i);
                        failed = 1;
                        goto restore;
                    }
                }
                host_read_ns += ns() - start;
            }
            printf("%zu,%u,%.3f,%.3f,%.3f,%.3f\n", bytes, round + 1,
                   BYTES_PER_ROUND * 1000.0 / write_ns,
                   BYTES_PER_ROUND * 1000.0 / read_ns,
                   BYTES_PER_ROUND * 1000.0 / host_write_ns,
                   BYTES_PER_ROUND * 1000.0 / host_read_ns);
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
