"""Careful pure Python: flat locals, one pass, each pair visited once."""

from array import array
from math import cos, floor, sin, sqrt

STATE = ("x", "y", "angle", "vx", "vy", "omega")


def _advance(world, state, load, steps):
    p = world["params"]
    dt, gx, gy, drag, spin = p["dt"], p["gx"], p["gy"], p["drag"], p["spin_drag"]
    stiffness, damping, tangent = p["stiffness"], p["damping"], p["tangent"]
    friction = p["friction"]
    xmin, xmax, ymin, ymax = p["xmin"], p["xmax"], p["ymin"], p["ymax"]
    x, y, angle, vx, vy, omega = (state[name] for name in STATE)
    body, radius = world["body"], world["radius"]
    offsets = list(zip(body, world["lx"], world["ly"], radius))
    inv_mass, inv_inertia = world["inv_mass"], world["inv_inertia"]
    springs = list(
        zip(*(world["spring_" + name] for name in ("a", "b", "rest", "k", "c")))
    )
    cell = 2.0 * max(radius, default=0.0) or 1.0
    around = [(ox, oy) for ox in (-1, 0, 1) for oy in (-1, 0, 1)]

    for _ in range(steps):
        fx = [-drag * v for v in vx]
        fy = [-drag * v for v in vy]
        torque = [-spin * w for w in omega]
        cosines, sines = list(map(cos, angle)), list(map(sin, angle))
        placed, cells = [], {}

        def push_apart(nx, ny, depth, rvx, rvy):
            push = stiffness * depth * (1.0 - damping * (rvx * nx + rvy * ny))
            if push < 0.0:
                push = 0.0
            limit = friction * push
            grip = tangent * (rvy * nx - rvx * ny)
            grip = limit if grip > limit else -limit if grip < -limit else grip
            return -grip * ny - push * nx, grip * nx - push * ny, push

        for j, (b, lx, ly, r) in enumerate(offsets):
            c, s = cosines[b], sines[b]
            ax, ay = c * lx - s * ly, s * lx + c * ly
            px, py = x[b] + ax, y[b] + ay
            cx, cy = floor(px / cell), floor(py / cell)
            for ox, oy in around:
                for i, a, qx, qy, bx, by, q in cells.get((cx + ox, cy + oy), ()):
                    dx, dy, reach = px - qx, py - qy, r + q
                    square = dx * dx + dy * dy
                    if square >= reach * reach or a == b:
                        continue
                    d = sqrt(square)
                    nx, ny = (dx / d, dy / d) if d else (1.0, 0.0)
                    ix, iy = bx + q * nx, by + q * ny
                    jx, jy = ax - r * nx, ay - r * ny
                    rvx = vx[b] - omega[b] * jy - vx[a] + omega[a] * iy
                    rvy = vy[b] + omega[b] * jx - vy[a] - omega[a] * ix
                    ux, uy, push = push_apart(nx, ny, reach - d, rvx, rvy)
                    fx[a] += ux
                    fy[a] += uy
                    torque[a] += ix * uy - iy * ux
                    fx[b] -= ux
                    fy[b] -= uy
                    torque[b] -= jx * uy - jy * ux
                    load[i] += dt * push
                    load[j] += dt * push
            cells.setdefault((cx, cy), []).append((j, b, px, py, ax, ay, r))
            placed.append((b, px, py, ax, ay))
            for nx, ny, gap in (
                (-1.0, 0.0, px - xmin),
                (1.0, 0.0, xmax - px),
                (0.0, -1.0, py - ymin),
                (0.0, 1.0, ymax - py),
            ):
                if gap < r:
                    wx, wy = ax + r * nx, ay + r * ny
                    rvx, rvy = omega[b] * wy - vx[b], -omega[b] * wx - vy[b]
                    ux, uy, push = push_apart(nx, ny, r - gap, rvx, rvy)
                    fx[b] += ux
                    fy[b] += uy
                    torque[b] += wx * uy - wy * ux
                    load[j] += dt * push

        for i, j, rest, k, c in springs:
            a, qx, qy, ix, iy = placed[i]
            b, px, py, jx, jy = placed[j]
            dx, dy = px - qx, py - qy
            length = sqrt(dx * dx + dy * dy)
            if not length:
                continue
            nx, ny = dx / length, dy / length
            rvx = vx[b] - omega[b] * jy - vx[a] + omega[a] * iy
            rvy = vy[b] + omega[b] * jx - vy[a] - omega[a] * ix
            pull = k * (length - rest) + c * (rvx * nx + rvy * ny)
            ux, uy = pull * nx, pull * ny
            fx[a] += ux
            fy[a] += uy
            torque[a] += ix * uy - iy * ux
            fx[b] -= ux
            fy[b] -= uy
            torque[b] -= jx * uy - jy * ux

        for b, inverse in enumerate(inv_mass):
            if inverse > 0.0:
                vx[b] += dt * (fx[b] * inverse + gx)
                vy[b] += dt * (fy[b] * inverse + gy)
            omega[b] += dt * torque[b] * inv_inertia[b]
            x[b] += dt * vx[b]
            y[b] += dt * vy[b]
            angle[b] += dt * omega[b]


def simulate(worlds, steps):
    results = []
    for world in worlds:
        state = {name: array("d", world[name]) for name in STATE}
        load = array("d", bytes(8 * len(world["body"])))
        _advance(world, state, load, steps)
        results.append({**state, "load": load})
    return results
