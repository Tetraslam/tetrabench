"""Batched 2D rigid-body kernel, backed by kernel.c. See build.sh."""

import ctypes
from array import array
from pathlib import Path

STATE = ("x", "y", "angle", "vx", "vy", "omega")
CONSTANT = (
    "inv_mass", "inv_inertia", "body", "lx", "ly", "radius",
    "spring_a", "spring_b", "spring_rest", "spring_k", "spring_c",
)  # fmt: skip
PARAMS = (
    "dt", "gx", "gy", "stiffness", "damping", "tangent", "friction", "drag",
    "spin_drag", "xmin", "xmax", "ymin", "ymax",
)  # fmt: skip

_run = ctypes.CDLL(str(Path(__file__).with_name("libkernel.so"))).fusion_simulate
_run.restype = ctypes.c_int
_run.argtypes = [ctypes.c_int32] * 4 + [ctypes.c_void_p] * (
    1 + len(CONSTANT) + len(STATE) + 1
)


def simulate(worlds, steps):
    """Advance every world by `steps` and return one result dict per world.

    A result holds the final x, y, angle, vx, vy, omega per body and `load`, the
    normal impulse each particle received from contacts. Inputs are not modified.
    """
    results = []
    for world in worlds:
        params = array("d", map(world["params"].__getitem__, PARAMS))
        result = {name: world[name][:] for name in STATE}
        result["load"] = array("d", bytes(8 * len(world["body"])))
        columns = [params, *map(world.__getitem__, CONSTANT), *result.values()]
        status = _run(
            len(world["x"]), len(world["body"]), len(world["spring_a"]), steps,
            *[column.buffer_info()[0] for column in columns],
        )  # fmt: skip
        if status:
            raise MemoryError("fusion kernel ran out of memory")
        results.append(result)
    return results
