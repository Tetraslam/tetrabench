/* A small smoke benchmark. The verifier uses a different, randomized workload,
 * paced latency rounds, and many more correctness checks. */
#define _GNU_SOURCE
#include "router.h"

#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

enum { THREADS = 8, EVENTS = 12500, CAPACITY = 256 };

static router_t *router;
static pthread_barrier_t barrier;
static _Atomic uint64_t delivered;

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

static void *produce(void *arg) {
    uint32_t id = (uintptr_t)arg;
    pthread_barrier_wait(&barrier);
    for (uint64_t i = 0; i < EVENTS; i++) {
        char topic[ROUTER_MAX_TOPIC + 1];
        int len = snprintf(topic, sizeof topic, "domain%lu.item%lu.%s", i % 8, i * 7 % 997,
                           i & 1 ? "done" : "fail");
        if (router_publish(router, id, topic, len, (uint64_t[2]){i, 0})) abort();
    }
    return NULL;
}

static void *consume(void *arg) {
    uint32_t id = (uintptr_t)arg;
    router_event batch[64];
    uint64_t last[THREADS] = {0};
    size_t n;
    pthread_barrier_wait(&barrier);
    while ((n = router_recv(router, id, batch, 64)))
        for (size_t i = 0; i < n; i++, delivered++) {
            uint64_t *prev = &last[batch[i].producer];
            if (batch[i].data[0] + 1 <= *prev) {
                fprintf(stderr, "reordered or duplicated event\n");
                exit(1);
            }
            *prev = batch[i].data[0] + 1;
        }
    return NULL;
}

int main(void) {
    pthread_t producers[THREADS], consumers[THREADS];
    router = router_create(THREADS, THREADS, CAPACITY);
    for (uint32_t c = 0; c < THREADS; c++) {
        char pattern[64];
        snprintf(pattern, sizeof pattern, "domain%u.*", c);
        router_subscribe(router, c, pattern);
        snprintf(pattern, sizeof pattern, "*.item%u?.fail", c + 1);
        router_subscribe(router, c, pattern);
        for (int i = 0; i < 30; i++) {
            snprintf(pattern, sizeof pattern, "domain%u.item%d.done", (c + i) % 8, i * 31);
            router_subscribe(router, c, pattern);
        }
    }
    pthread_barrier_init(&barrier, NULL, 2 * THREADS + 1);
    for (uintptr_t i = 0; i < THREADS; i++) {
        pthread_create(&producers[i], NULL, produce, (void *)i);
        pthread_create(&consumers[i], NULL, consume, (void *)i);
    }
    pthread_barrier_wait(&barrier);
    double start = now();
    for (int i = 0; i < THREADS; i++) pthread_join(producers[i], NULL);
    router_close(router);
    for (int i = 0; i < THREADS; i++) pthread_join(consumers[i], NULL);
    double elapsed = now() - start;
    printf("%.0f events/s, %lu deliveries in %.3f s\n", THREADS * EVENTS / elapsed, delivered, elapsed);
    router_destroy(router);
}
