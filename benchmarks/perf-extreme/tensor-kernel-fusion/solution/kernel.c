/* One fused pass per step: place, contacts, walls, springs, integrate.
 *
 * Contacts come from a list of nearby pairs that includes a margin (`skin`), so the
 * spatial hash is rebuilt only once some particle has moved half that margin. */
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef double real;

typedef struct {
    double dt, gx, gy, stiffness, damping, tangent, friction, drag, spin_drag;
    double xmin, xmax, ymin, ymax;
} Params;

typedef struct {
    int64_t cx, cy;
    int32_t head, stamp;
} Cell;

typedef struct {
    int32_t i, j;
} Pair;

typedef struct {
    Pair *items;
    size_t count, capacity;
} Pairs;

typedef struct {
    real px, py, ax, ay, r;
    real bx, by; /* position when the pair list was built */
    int32_t body, next;
} Particle;

typedef struct {
    real fx, fy, torque;
} Force;

/* Returns the normal push; writes the force on the first body. */
static inline real contact(const Params *k, real nx, real ny, real pen, real rvx,
                           real rvy, real *fx, real *fy) {
    real separating = rvx * nx + rvy * ny;
    real sliding = rvy * nx - rvx * ny;
    real push = k->stiffness * pen * (1.0 - k->damping * separating);
    if (push < 0.0) push = 0.0;
    real limit = k->friction * push;
    real grip = k->tangent * sliding;
    if (grip > limit) grip = limit;
    if (grip < -limit) grip = -limit;
    *fx = -grip * ny - push * nx;
    *fy = grip * nx - push * ny;
    return push;
}

static inline uint64_t hash_cell(int64_t cx, int64_t cy) {
    uint64_t h = (uint64_t)cx * 0x9E3779B97F4A7C15ull ^ (uint64_t)cy * 0xC2B2AE3D27D4EB4Full;
    return h ^ (h >> 29);
}

/* Exact-key open addressing. A cell whose stamp is old counts as empty. */
static inline Cell *find(Cell *table, uint64_t mask, int64_t cx, int64_t cy, int32_t stamp) {
    uint64_t slot = hash_cell(cx, cy) & mask;
    while (table[slot].stamp == stamp && (table[slot].cx != cx || table[slot].cy != cy))
        slot = (slot + 1) & mask;
    return &table[slot];
}

/* Collect pairs i < j of different bodies closer than touching plus `skin`. */
static int find_pairs(Pairs *pairs, Cell *table, uint64_t mask, int32_t stamp,
                      Particle *parts, int32_t np, real inv_cell, real skin) {
    pairs->count = 0;
    for (int32_t j = 0; j < np; j++) {
        Particle *q = &parts[j];
        q->bx = q->px;
        q->by = q->py;
        const int64_t cx = (int64_t)floor(q->px * inv_cell);
        const int64_t cy = (int64_t)floor(q->py * inv_cell);
        for (int ox = -1; ox <= 1; ox++) {
            for (int oy = -1; oy <= 1; oy++) {
                const Cell *cell = find(table, mask, cx + ox, cy + oy, stamp);
                if (cell->stamp != stamp) continue;
                for (int32_t i = cell->head; i >= 0; i = parts[i].next) {
                    const real dx = q->px - parts[i].px, dy = q->py - parts[i].py;
                    const real near = q->r + parts[i].r + skin;
                    if (dx * dx + dy * dy >= near * near || q->body == parts[i].body)
                        continue;
                    if (pairs->count == pairs->capacity) {
                        const size_t grown = 2 * pairs->capacity + 256;
                        Pair *items = realloc(pairs->items, grown * sizeof *items);
                        if (!items) return -1;
                        pairs->items = items;
                        pairs->capacity = grown;
                    }
                    pairs->items[pairs->count++] = (Pair){i, j};
                }
            }
        }
        Cell *home = find(table, mask, cx, cy, stamp);
        q->next = home->stamp == stamp ? home->head : -1;
        *home = (Cell){cx, cy, j, stamp};
    }
    return 0;
}

/* Returns 0, or -1 when out of memory. */
int fusion_simulate(int32_t nb, int32_t np, int32_t ns, int32_t steps, const Params *k,
                    const double *inv_mass, const double *inv_inertia,
                    const int32_t *body, const double *lx, const double *ly,
                    const double *radius, const int32_t *sa, const int32_t *sb,
                    const double *rest, const double *sk, const double *sc,
                    double *x, double *y, double *angle, double *vx, double *vy,
                    double *omega, double *load) {
    uint64_t size = 16;
    while (size < 2 * (uint64_t)np) size *= 2;
    const uint64_t mask = size - 1;
    Cell *table = calloc(size, sizeof *table);
    Particle *parts = calloc((size_t)np + 1, sizeof *parts);
    Force *force = malloc((size_t)(nb + 1) * sizeof *force);
    double *trig = calloc((size_t)nb + 1, 2 * sizeof *trig);
    Pairs pairs = {0};
    int status = -1;
    if (!table || !parts || !force || !trig) goto done;

    real widest = 0.0;
    int turns = 0; /* Any particle off its body centre? If not, skip the trig. */
    for (int32_t p = 0; p < np; p++) {
        if (radius[p] > widest) widest = radius[p];
        parts[p].r = radius[p];
        parts[p].body = body[p];
        turns |= lx[p] != 0.0 || ly[p] != 0.0;
    }
    const real skin = 0.25 * widest;
    const real width = 2.0 * widest + skin;
    const real inv_cell = 1.0 / (width > 0.0 ? width * (1.0 + 1e-9) : 1.0);
    /* Slightly under (skin / 2)^2, to absorb rounding. */
    const real slack = 0.249 * skin * skin;
    const real dt = k->dt;

    for (int32_t step = 1; step <= steps; step++) {
        for (int32_t b = 0; b < nb; b++) {
            force[b].fx = -k->drag * vx[b];
            force[b].fy = -k->drag * vy[b];
            force[b].torque = -k->spin_drag * omega[b];
            if (turns) {
                trig[2 * b] = cos(angle[b]);
                trig[2 * b + 1] = sin(angle[b]);
            }
        }

#define APPLY(B, FX, FY, AX, AY)                       \
    do {                                               \
        force[B].fx += (FX);                           \
        force[B].fy += (FY);                           \
        force[B].torque += (AX) * (FY) - (AY) * (FX);  \
    } while (0)

        int stale = step == 1;
        for (int32_t p = 0; p < np; p++) {
            Particle *q = &parts[p];
            const int32_t b = q->body;
            const real c = trig[2 * b], s = trig[2 * b + 1];
            q->ax = c * lx[p] - s * ly[p];
            q->ay = s * lx[p] + c * ly[p];
            q->px = x[b] + q->ax;
            q->py = y[b] + q->ay;

            const real mx = q->px - q->bx, my = q->py - q->by;
            stale |= !(mx * mx + my * my <= slack);

            const real gaps[4] = {q->px - k->xmin, k->xmax - q->px, q->py - k->ymin,
                                  k->ymax - q->py};
            static const real normals[4][2] = {{-1, 0}, {1, 0}, {0, -1}, {0, 1}};
            for (int w = 0; w < 4; w++) {
                if (!(gaps[w] < q->r)) continue;
                const real nx = normals[w][0], ny = normals[w][1];
                const real ax = q->ax + q->r * nx, ay = q->ay + q->r * ny;
                real fx, fy;
                const real push = contact(k, nx, ny, q->r - gaps[w], omega[b] * ay - vx[b],
                                          -omega[b] * ax - vy[b], &fx, &fy);
                APPLY(b, fx, fy, ax, ay);
                load[p] += dt * push;
            }
        }

        if (stale && find_pairs(&pairs, table, mask, step, parts, np, inv_cell, skin))
            goto done;
        for (size_t n = 0; n < pairs.count; n++) {
            const int32_t i = pairs.items[n].i, j = pairs.items[n].j;
            const Particle *a = &parts[i], *b = &parts[j];
            const real dx = b->px - a->px, dy = b->py - a->py, reach = a->r + b->r;
            const real d2 = dx * dx + dy * dy;
            if (d2 >= reach * reach) continue;
            const real d = sqrt(d2), inv = 1.0 / d;
            const real nx = d > 0.0 ? dx * inv : 1.0, ny = d > 0.0 ? dy * inv : 0.0;
            const int32_t A = a->body, B = b->body;
            const real aax = a->ax + a->r * nx, aay = a->ay + a->r * ny;
            const real bax = b->ax - b->r * nx, bay = b->ay - b->r * ny;
            const real rvx = (vx[B] - omega[B] * bay) - (vx[A] - omega[A] * aay);
            const real rvy = (vy[B] + omega[B] * bax) - (vy[A] + omega[A] * aax);
            real fx, fy;
            const real push = contact(k, nx, ny, reach - d, rvx, rvy, &fx, &fy);
            APPLY(A, fx, fy, aax, aay);
            APPLY(B, -fx, -fy, bax, bay);
            load[i] += dt * push;
            load[j] += dt * push;
        }

        for (int32_t i = 0; i < ns; i++) {
            const Particle *a = &parts[sa[i]], *b = &parts[sb[i]];
            const real dx = b->px - a->px, dy = b->py - a->py;
            const real length = sqrt(dx * dx + dy * dy);
            if (length == 0.0) continue;
            const real nx = dx / length, ny = dy / length;
            const int32_t A = a->body, B = b->body;
            const real rvx = (vx[B] - omega[B] * b->ay) - (vx[A] - omega[A] * a->ay);
            const real rvy = (vy[B] + omega[B] * b->ax) - (vy[A] + omega[A] * a->ax);
            const real pull = sk[i] * (length - rest[i]) + sc[i] * (rvx * nx + rvy * ny);
            APPLY(A, pull * nx, pull * ny, a->ax, a->ay);
            APPLY(B, -pull * nx, -pull * ny, b->ax, b->ay);
        }

        for (int32_t b = 0; b < nb; b++) {
            if (inv_mass[b] > 0.0) {
                vx[b] += dt * (force[b].fx * inv_mass[b] + k->gx);
                vy[b] += dt * (force[b].fy * inv_mass[b] + k->gy);
            }
            omega[b] += dt * force[b].torque * inv_inertia[b];
            x[b] += dt * vx[b];
            y[b] += dt * vy[b];
            angle[b] += dt * omega[b];
        }
    }
    status = 0;
done:
    free(table);
    free(parts);
    free(force);
    free(trig);
    free(pairs.items);
    return status;
}
