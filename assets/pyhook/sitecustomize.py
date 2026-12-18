"""Loaded by every Python started inside a `job` (job.py puts this folder on PYTHONPATH).

Process-pool workers inherit the job's thread variables (OMP_NUM_THREADS=22, ...), so a pool of 8 workers runs
8 x 22 BLAS/OpenMP threads on 22 cores. This gives each multiprocessing / ProcessPoolExecutor worker
JOB_POOL_THREADS threads (default 1) instead, whatever the start method:
  * spawn / forkserver: the worker is a fresh interpreter; set the variables before numpy & co. load.
  * fork: the libraries are already loaded and sized; lower their thread counts directly.
The main process is untouched. joblib/loky workers size themselves and are left alone.
JOB_POOL_HOOK=0 turns it off. It never raises: a failure here only means the old behaviour.
"""
import os
import sys

_VARS = ("OMP_NUM_THREADS", "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS", "NUMEXPR_NUM_THREADS",
         "NUMBA_NUM_THREADS", "POLARS_MAX_THREADS", "RAYON_NUM_THREADS", "JOB_THREADS",
         "BLIS_NUM_THREADS", "VECLIB_MAXIMUM_THREADS")


def _n():
    try:
        return max(1, int(os.environ.get("JOB_POOL_THREADS", "1")))
    except ValueError:
        return 1


def _set_env(n):
    for v in _VARS:
        os.environ[v] = str(n)
    os.environ["JOB_POOL_WORKER"] = "1"


def _limit_loaded(n):
    """Like threadpoolctl: call the set-threads entry point of each BLAS/OpenMP library already mapped in."""
    import ctypes
    try:
        with open("/proc/self/maps") as f:
            paths = {ln.split(None, 5)[5].strip() for ln in f if ln.count(" ") >= 5 and ".so" in ln}
    except OSError:
        return
    calls = (("openblas", ("openblas_set_num_threads", "openblas_set_num_threads64_", "scipy_openblas_set_num_threads64_")),
             ("mkl_rt", ("MKL_Set_Num_Threads",)),
             ("blis", ("bli_thread_set_num_threads",)),
             ("gomp", ("omp_set_num_threads",)), ("iomp", ("omp_set_num_threads",)), ("libomp", ("omp_set_num_threads",)))
    for p in paths:
        base = os.path.basename(p)
        for key, funcs in calls:
            if key not in base:
                continue
            try:
                lib = ctypes.CDLL(p, mode=os.RTLD_NOLOAD | os.RTLD_LAZY)
            except OSError:
                continue
            for fn in funcs:
                f = getattr(lib, fn, None)
                if f is not None:
                    try:
                        f(ctypes.c_int(n))
                    except Exception:
                        pass


def _after_fork():
    # Only forks made by multiprocessing (pool workers); subprocess's fork+exec doesn't run these hooks.
    if "multiprocessing" not in sys.modules or os.environ.get("JOB_POOL_WORKER"):
        return
    try:
        n = _n()
        _set_env(n)
        _limit_loaded(n)
    except Exception:
        pass


def _install():
    if not os.environ.get("JOB_ID") or os.environ.get("JOB_POOL_HOOK", "1") == "0":
        return
    try:
        with open("/proc/self/cmdline", "rb") as f:
            cmd = f.read().replace(b"\0", b" ")
    except OSError:
        cmd = b""
    if b"loky" in cmd:
        return
    if not os.environ.get("JOB_POOL_WORKER") and b"multiprocessing" in cmd and (b"spawn_main" in cmd or b"forkserver" in cmd):
        _set_env(_n())  # fresh interpreter: nothing loaded yet, the variables are enough
    os.register_at_fork(after_in_child=_after_fork)


try:
    _install()
except Exception:
    pass


def _chain():
    """Run any other sitecustomize this one shadows (rare in conda/pixi envs)."""
    import importlib.machinery
    import importlib.util
    here = os.path.dirname(os.path.abspath(__file__))
    rest = [p for p in sys.path if os.path.abspath(p or ".") != here]
    spec = importlib.machinery.PathFinder.find_spec("sitecustomize", rest)
    if spec and spec.origin and os.path.abspath(spec.origin) != os.path.abspath(__file__):
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)


try:
    _chain()
except Exception:
    pass
