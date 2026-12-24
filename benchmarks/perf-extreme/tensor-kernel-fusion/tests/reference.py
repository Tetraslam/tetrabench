"""Batched 2D rigid-body kernel. Readable, deterministic, and slow.

A world is a dict of `array.array` columns plus a `params` dict of floats.

    bodies     x y angle vx vy omega inv_mass inv_inertia          ('d')
    particles  body ('i')  lx ly radius                            ('d')
    springs    spring_a spring_b ('i')  spring_rest spring_k spring_c ('d')
    params     dt gx gy stiffness damping tangent friction drag spin_drag
               xmin xmax ymin ymax

A body is a rigid set of disc particles at fixed local offsets (lx, ly).
Springs join two particles by index. Bodies with inv_mass == 0 feel no force or
gravity but still move at their own velocity.
"""

import math
from array import array

STATE = ("x", "y", "angle", "vx", "vy", "omega")


def _sub(a, b):
    return (a[0] - b[0], a[1] - b[1])


def _dot(a, b):
    return a[0] * b[0] + a[1] * b[1]


def _place(world, state):
    """World-space centre of every particle, and its arm from the body centre."""
    centres, arms = [], []
    for p, body in enumerate(world["body"]):
        c, s = math.cos(state["angle"][body]), math.sin(state["angle"][body])
        lx, ly = world["lx"][p], world["ly"][p]
        arm = (c * lx - s * ly, s * lx + c * ly)
        arms.append(arm)
        centres.append((state["x"][body] + arm[0], state["y"][body] + arm[1]))
    return centres, arms


def _velocity(state, body, arm):
    """Velocity of a point fixed to `body` at `arm` from its centre."""
    w = state["omega"][body]
    return (state["vx"][body] - w * arm[1], state["vy"][body] + w * arm[0])


def _grid(centres, cell):
    cells = {}
    for p, (x, y) in enumerate(centres):
        key = (math.floor(x / cell), math.floor(y / cell))
        cells.setdefault(key, []).append(p)
    return cells


def _contact(params, normal, penetration, relative):
    """Force on the first body, and the normal force magnitude.

    `normal` points from first to second; `relative` is second minus first.
    """
    tangent = (-normal[1], normal[0])
    separating = _dot(relative, normal)
    sliding = _dot(relative, tangent)
    push = params["stiffness"] * penetration * (1.0 - params["damping"] * separating)
    push = max(0.0, push)
    limit = params["friction"] * push
    grip = max(-limit, min(limit, params["tangent"] * sliding))
    force = (
        grip * tangent[0] - push * normal[0],
        grip * tangent[1] - push * normal[1],
    )
    return force, push


def _pair_forces(world, state, centres, arms):
    """Contacts between particles of different bodies, as (particle, force, arm, push)."""
    params, radius, body = world["params"], world["radius"], world["body"]
    cell = 2.0 * max(radius, default=0.0) or 1.0
    cells = _grid(centres, cell)
    out = []
    for i, centre in enumerate(centres):
        cx, cy = math.floor(centre[0] / cell), math.floor(centre[1] / cell)
        for ox in (-1, 0, 1):
            for oy in (-1, 0, 1):
                for j in cells.get((cx + ox, cy + oy), ()):
                    if body[i] == body[j]:
                        continue
                    delta = _sub(centres[j], centre)
                    distance = math.sqrt(_dot(delta, delta))
                    penetration = radius[i] + radius[j] - distance
                    if penetration <= 0.0:
                        continue
                    if distance == 0.0:
                        # Coincident centres: the lower index is pushed towards -x.
                        normal = (1.0, 0.0) if i < j else (-1.0, 0.0)
                    else:
                        normal = (delta[0] / distance, delta[1] / distance)
                    arm_i = (
                        arms[i][0] + radius[i] * normal[0],
                        arms[i][1] + radius[i] * normal[1],
                    )
                    arm_j = (
                        arms[j][0] - radius[j] * normal[0],
                        arms[j][1] - radius[j] * normal[1],
                    )
                    relative = _sub(
                        _velocity(state, body[j], arm_j),
                        _velocity(state, body[i], arm_i),
                    )
                    force, push = _contact(params, normal, penetration, relative)
                    out.append((i, force, arm_i, push))
    return out


def _wall_forces(world, state, centres, arms):
    params, radius, body = world["params"], world["radius"], world["body"]
    out = []
    for i, (x, y) in enumerate(centres):
        for normal, gap in (
            ((-1.0, 0.0), x - params["xmin"]),
            ((1.0, 0.0), params["xmax"] - x),
            ((0.0, -1.0), y - params["ymin"]),
            ((0.0, 1.0), params["ymax"] - y),
        ):
            penetration = radius[i] - gap
            if penetration <= 0.0:
                continue
            arm = (
                arms[i][0] + radius[i] * normal[0],
                arms[i][1] + radius[i] * normal[1],
            )
            velocity = _velocity(state, body[i], arm)
            relative = (-velocity[0], -velocity[1])
            force, push = _contact(params, normal, penetration, relative)
            out.append((i, force, arm, push))
    return out


def _spring_forces(world, state, centres, arms):
    body = world["body"]
    out = []
    for a, b, rest, k, c in zip(
        world["spring_a"],
        world["spring_b"],
        world["spring_rest"],
        world["spring_k"],
        world["spring_c"],
    ):
        delta = _sub(centres[b], centres[a])
        length = math.sqrt(_dot(delta, delta))
        if length == 0.0:
            continue
        axis = (delta[0] / length, delta[1] / length)
        relative = _sub(
            _velocity(state, body[b], arms[b]), _velocity(state, body[a], arms[a])
        )
        pull = k * (length - rest) + c * _dot(relative, axis)
        out.append((a, (pull * axis[0], pull * axis[1]), arms[a], 0.0))
        out.append((b, (-pull * axis[0], -pull * axis[1]), arms[b], 0.0))
    return out


def _step(world, state, load):
    params, body = world["params"], world["body"]
    dt, count = params["dt"], len(state["x"])
    centres, arms = _place(world, state)

    fx = [-params["drag"] * v for v in state["vx"]]
    fy = [-params["drag"] * v for v in state["vy"]]
    torque = [-params["spin_drag"] * w for w in state["omega"]]
    for stage in (_pair_forces, _wall_forces, _spring_forces):
        for p, force, arm, push in stage(world, state, centres, arms):
            fx[body[p]] += force[0]
            fy[body[p]] += force[1]
            torque[body[p]] += arm[0] * force[1] - arm[1] * force[0]
            load[p] += dt * push

    # Semi-implicit Euler: velocities first, then positions from the new velocities.
    for b in range(count):
        inv_mass = world["inv_mass"][b]
        if inv_mass > 0.0:
            state["vx"][b] += dt * (fx[b] * inv_mass + params["gx"])
            state["vy"][b] += dt * (fy[b] * inv_mass + params["gy"])
        state["omega"][b] += dt * torque[b] * world["inv_inertia"][b]
        state["x"][b] += dt * state["vx"][b]
        state["y"][b] += dt * state["vy"][b]
        state["angle"][b] += dt * state["omega"][b]


def simulate(worlds, steps):
    """Advance every world by `steps` and return one result dict per world.

    A result holds the final x, y, angle, vx, vy, omega per body and `load`, the
    normal impulse each particle received from contacts. Inputs are not modified.
    """
    results = []
    for world in worlds:
        state = {name: array("d", world[name]) for name in STATE}
        load = array("d", bytes(8 * len(world["body"])))
        for _ in range(steps):
            _step(world, state, load)
        results.append({**state, "load": load})
    return results
