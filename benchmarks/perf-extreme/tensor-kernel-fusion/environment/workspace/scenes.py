"""Seeded scene generators. The verifier times fresh seeds of these three families."""

import math
import random
from array import array

DOUBLES = (
    "x", "y", "angle", "vx", "vy", "omega", "inv_mass", "inv_inertia",
    "lx", "ly", "radius", "spring_rest", "spring_k", "spring_c",
)  # fmt: skip
INTS = ("body", "spring_a", "spring_b")
DENSITY = 5.0


def empty_world(**params):
    world = {name: array("d") for name in DOUBLES}
    world.update((name, array("i")) for name in INTS)
    world["params"] = {
        "dt": 0.002, "gx": 0.0, "gy": -9.81,
        "stiffness": 2000.0, "damping": 0.05, "tangent": 4.0, "friction": 0.5,
        "drag": 0.05, "spin_drag": 0.01,
        "xmin": -math.inf, "xmax": math.inf, "ymin": -math.inf, "ymax": math.inf,
        **params,
    }  # fmt: skip
    return world


def add_body(world, x, y, discs, angle=0.0, velocity=(0.0, 0.0, 0.0), fixed=False):
    """Add a rigid body made of (lx, ly, radius) discs. Offsets are recentred."""
    masses = [DENSITY * math.pi * max(r, 0.05) ** 2 for _, _, r in discs]
    total = sum(masses)
    mx = sum(m * d[0] for m, d in zip(masses, discs)) / total
    my = sum(m * d[1] for m, d in zip(masses, discs)) / total
    inertia = 0.0
    index = len(world["x"])
    for mass, (lx, ly, r) in zip(masses, discs):
        lx, ly = lx - mx, ly - my
        inertia += mass * (max(r, 0.05) ** 2 / 2 + lx * lx + ly * ly)
        for name, value in (("body", index), ("lx", lx), ("ly", ly), ("radius", r)):
            world[name].append(value)
    row = {
        "x": x, "y": y, "angle": angle,
        "vx": velocity[0], "vy": velocity[1], "omega": velocity[2],
        "inv_mass": 0.0 if fixed else 1.0 / total,
        "inv_inertia": 0.0 if fixed else 1.0 / inertia,
    }  # fmt: skip
    for name, value in row.items():
        world[name].append(value)
    return index


def add_spring(world, a, b, k=300.0, c=0.5, stretch=1.0):
    """Join particles a and b, resting at `stretch` times their current distance."""

    def centre(p):
        body = world["body"][p]
        s, co = math.sin(world["angle"][body]), math.cos(world["angle"][body])
        lx, ly = world["lx"][p], world["ly"][p]
        return world["x"][body] + co * lx - s * ly, world["y"][body] + s * lx + co * ly

    rest = math.dist(centre(a), centre(b)) * stretch
    for name, value in (
        ("spring_a", a), ("spring_b", b),
        ("spring_rest", rest), ("spring_k", k), ("spring_c", c),
    ):  # fmt: skip
        world[name].append(value)


def random_discs(rng, most=4):
    count = rng.randint(1, most)
    if count == 1:
        return [(0.0, 0.0, rng.uniform(0.2, 0.45))]
    return [
        (rng.uniform(-0.35, 0.35), rng.uniform(-0.35, 0.35), rng.uniform(0.12, 0.3))
        for _ in range(count)
    ]


def random_velocity(rng, speed=2.0):
    return tuple(rng.uniform(-speed, speed) for _ in range(3))


def small_world(rng, bodies):
    """Mixed rigid bodies in a box with a few springs and its own parameters."""
    side = max(1, math.ceil(math.sqrt(bodies)))
    pitch = rng.uniform(0.8, 1.0)
    world = empty_world(
        gx=rng.uniform(-2, 2),
        gy=rng.uniform(-12, 2),
        stiffness=rng.uniform(1000, 2500),
        damping=rng.uniform(0, 0.08),
        tangent=rng.uniform(1, 6),
        friction=rng.uniform(0, 0.9),
        drag=rng.uniform(0, 0.2),
        xmin=-0.4,
        xmax=side * pitch - 0.4,
        ymin=-0.4,
        ymax=side * pitch - 0.4,
    )
    for b in range(bodies):
        add_body(
            world,
            (b % side) * pitch + rng.uniform(-0.1, 0.1),
            (b // side) * pitch + rng.uniform(-0.1, 0.1),
            random_discs(rng),
            rng.uniform(-math.pi, math.pi),
            random_velocity(rng),
            fixed=rng.random() < 0.08,
        )
    particles = len(world["body"])
    for _ in range(bodies // 4):
        a, b = rng.randrange(particles), rng.randrange(particles)
        if world["body"][a] != world["body"][b]:
            add_spring(world, a, b, stretch=rng.uniform(0.9, 1.1))
    return world


def batch(seed, worlds=24, bodies=24, steps=16):
    """Many small worlds with different parameters."""
    rng = random.Random(seed)
    return [small_world(rng, bodies) for _ in range(worlds)], steps


def pile(seed, bodies=800, steps=12):
    """One dense box of mixed-size discs, nearly all of them touching."""
    rng = random.Random(seed)
    side = math.ceil(math.sqrt(bodies))
    pitch = 0.5
    edge = side * pitch
    world = empty_world(xmin=-0.25, xmax=edge - 0.25, ymin=-0.25, ymax=edge - 0.25)
    for b in range(bodies):
        add_body(
            world,
            (b % side) * pitch + rng.uniform(-0.08, 0.08),
            (b // side) * pitch + rng.uniform(-0.08, 0.08),
            [(0.0, 0.0, rng.uniform(0.2, 0.3))],
            velocity=random_velocity(rng),
        )
    return [world], steps


def sparse(seed, clusters=70, steps=12):
    """Small sprung clusters scattered over a huge unbounded plane."""
    rng = random.Random(seed)
    world = empty_world(gy=0.0)
    for _ in range(clusters):
        cx, cy = rng.uniform(-50000, 50000), rng.uniform(-50000, 50000)
        first = len(world["body"])
        for b in range(12):
            turn = b * math.tau / 12
            add_body(
                world,
                cx + 0.9 * math.cos(turn) + rng.uniform(-0.05, 0.05),
                cy + 0.9 * math.sin(turn) + rng.uniform(-0.05, 0.05),
                [(0.0, 0.0, rng.uniform(0.2, 0.3))],
                velocity=random_velocity(rng),
            )
        for b in range(12):
            add_spring(world, first + b, first + (b + 1) % 12)
    return [world], steps


FAMILIES = {"batch": batch, "pile": pile, "sparse": sparse}
