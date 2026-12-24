"""Hidden correctness cases. Every case is rebuilt from a fresh seed on each run.

Cases must stay well conditioned: centres that nearly coincide, or stiff forces on very
light bodies, amplify rounding until a correct solution misses the tolerance. Coincident
centres are therefore tested only when exact.
"""

import math
import random

from scenes import (
    add_body,
    add_spring,
    batch,
    empty_world,
    pile,
    random_discs,
    random_velocity,
    small_world,
    sparse,
)


def disc(radius=0.3):
    return [(0.0, 0.0, radius)]


def coincident(rng):
    """Exactly equal centres, including a triple, and a coincident spring."""
    worlds = []
    for count in (2, 3):
        world = empty_world(gx=rng.uniform(-3, 3))
        x, y = rng.uniform(-5, 5), rng.uniform(-5, 5)
        for _ in range(count):
            add_body(world, x, y, disc(rng.uniform(0.2, 0.4)))
        add_spring(world, 1, 0, k=200.0)
        worlds.append(world)
    return worlds, 1


def touching(rng):
    """Exact tangency is no contact. Binary fractions keep the arithmetic exact."""
    world = empty_world(gx=0.0, gy=0.0, drag=0.0)
    for x, y in ((0.0, 0.0), (0.5, 0.0), (0.0, 0.5), (-0.5, 0.0)):
        add_body(world, x, y, disc(0.25))
    add_body(world, 0.5, 0.46875, disc(0.25), velocity=random_velocity(rng))
    return [world], 20


def neighbours(rng):
    """Isolated overlapping pairs in every direction, across cell and sign borders."""
    world = empty_world(gy=0.0)
    for n in range(96):
        turn = n * math.tau / 96 + rng.uniform(0, 0.05)
        cx, cy = (n % 10 - 5) * 3.17 + rng.random(), (n // 10 - 5) * 3.17 + rng.random()
        gap = rng.uniform(0.7, 0.99) * 0.6
        for side in (-0.5, 0.5):
            add_body(
                world,
                cx + side * gap * math.cos(turn),
                cy + side * gap * math.sin(turn),
                disc(),
                velocity=random_velocity(rng),
            )
    return [world], 20


def mixed_radii(rng):
    """One huge disc, many tiny ones, and points of radius zero."""
    world = empty_world(gy=rng.uniform(-9, 9), stiffness=300.0, tangent=1.0)
    add_body(world, 0.0, 0.0, disc(5.0), velocity=(0.0, 0.0, 1.5))
    for n in range(66):
        turn, out = n * math.tau / 66 + rng.uniform(0, 0.02), rng.uniform(4.95, 5.2)
        radius = rng.choice((0.0, 0.2, 0.3))
        add_body(world, out * math.cos(turn), out * math.sin(turn), disc(radius))
    points = empty_world(ymin=-0.01)
    for _ in range(5):
        add_body(points, rng.random(), rng.random(), disc(0.0))
    return [world, points], 25


def far_away(rng):
    """Clusters at huge positive and negative coordinates in one unbounded world."""
    world = empty_world()
    for cx, cy in ((4e6, -3e6), (-4e6, 5e6), (0.0, 0.0), (7.0, -9e6)):
        for _ in range(8):
            add_body(
                world,
                cx + rng.uniform(-0.6, 0.6),
                cy + rng.uniform(-0.6, 0.6),
                disc(rng.uniform(0.2, 0.35)),
                velocity=random_velocity(rng),
            )
    return [world], 20


def crowded(rng):
    """Everything overlaps everything, so any per-cell capacity limit overflows."""
    world = empty_world(stiffness=60.0)
    for _ in range(90):
        add_body(world, rng.uniform(0, 0.4), rng.uniform(0, 0.4), disc(0.4))
    return [world], 5


def spinning(rng):
    """Friction and torque: fast spin against walls, wide angles, kinematic bodies."""
    worlds = []
    for friction in (0.0, 0.3, 2.0):
        world = empty_world(
            friction=friction, xmin=-1.0, xmax=1.4, ymin=-1.0, ymax=1.4, tangent=8.0
        )
        for b in range(9):
            add_body(
                world,
                (b % 3) * 0.6 - 0.4,
                (b // 3) * 0.6 - 0.4,
                random_discs(rng),
                angle=rng.uniform(-300, 300),
                velocity=(*random_velocity(rng)[:2], rng.uniform(-30, 30)),
                fixed=b in (2, 4),
            )
        worlds.append(world)
    return worlds, 40


def springs(rng):
    """Shared, duplicate, and same-body springs with no contacts to hide errors."""
    world = empty_world(friction=0.0)
    for b in range(30):
        discs = [(-0.2, 0.0, 0.1), (0.2, 0.1, 0.15)]
        add_body(world, b * 1.5, rng.random(), discs, velocity=random_velocity(rng))
    for _ in range(80):
        a, b = rng.sample(range(60), 2)
        add_spring(world, a, b, k=rng.uniform(0.5, 6), stretch=rng.uniform(0.8, 1.2))
    add_spring(world, 0, 1, stretch=0.5)
    add_spring(world, 0, 2, k=9.0, stretch=1.3)
    add_spring(world, 0, 2, k=9.0, stretch=1.3)
    return [world], 40


def shapes(rng):
    """Uneven batches: empty worlds between full ones, and differing sizes."""
    worlds = [empty_world(), small_world(rng, 1), empty_world()]
    worlds += [small_world(rng, rng.randint(2, 30)) for _ in range(6)]
    worlds.append(empty_world(gx=1.0))
    return worlds, 15


def long_run(rng):
    return [small_world(rng, 14) for _ in range(3)], 150


CASES = {
    "empty_batch": lambda rng: ([], 5),
    "zero_steps": lambda rng: ([small_world(rng, 6)], 0),
    "coincident": coincident,
    "touching": touching,
    "neighbours": neighbours,
    "mixed_radii": mixed_radii,
    "far_away": far_away,
    "crowded": crowded,
    "spinning": spinning,
    "springs": springs,
    "shapes": shapes,
    "long_run": long_run,
    "batch_a": lambda rng: batch(rng.random(), worlds=10, bodies=16, steps=15),
    "batch_b": lambda rng: batch(rng.random(), worlds=4, bodies=50, steps=15),
    "pile": lambda rng: pile(rng.random(), bodies=300, steps=15),
    "sparse": lambda rng: sparse(rng.random(), clusters=25, steps=15),
}


def build(seed):
    """Yield (name, worlds, steps). Each case has its own random stream."""
    for name, make in CASES.items():
        yield name, *make(random.Random(f"{seed}/{name}"))
