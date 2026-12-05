"""Sliding-window trend estimates for the Linux soak sampler."""

from bisect import bisect_left, bisect_right, insort
from collections import Counter, deque
from math import ceil, erfc, sqrt
from statistics import median

MINUTE = 60
HOUR = 60 * MINUTE
DAY = 24 * HOUR
MIN_SAMPLES = 30
COMPRESSED_MIN_REAL_SPAN = MINUTE
LATENCY_BUCKET = 2 * MINUTE
P_LIMIT = 0.01
DEFAULT_LIMITS = {
    "rss_percent": 10,
    "rss_mib": 8,
    "fds": 5,
    "threads": 2,
    "disk_mib": 50,
    "latency_percent": 25,
}


def theil_sen(points):
    """Median of the slopes between all pairs of observations."""
    return median(
        (y1 - y0) / (t1 - t0)
        for j, (t1, y1) in enumerate(points)
        for t0, y0 in points[:j]
    )


def mann_kendall(values):
    """Two-sided p-value with a continuity correction and corrected for ties."""
    ordered = []
    score = 0
    for value in values:
        score += bisect_left(ordered, value) - (len(ordered) - bisect_right(ordered, value))
        insort(ordered, value)
    n = len(values)
    ties = sum(t * (t - 1) * (2 * t + 5) for t in Counter(values).values())
    variance = (n * (n - 1) * (2 * n + 5) - ties) / 18
    return erfc((abs(score) - 1) / sqrt(2 * variance)) if variance and score else 1.0


class Trend:
    def __init__(self, window=2 * HOUR, warmup=15 * MINUTE, limits=None, time_scale=1):
        # Timestamps and projections use workload time. Leave room in the
        # window to collect a full minute of real observations after warm-up.
        self.min_span = COMPRESSED_MIN_REAL_SPAN * time_scale if time_scale > 1 else 0
        self.window = max(window, 2 * self.min_span)
        self.warmup = warmup
        self.limits = DEFAULT_LIMITS if limits is None else limits
        self.rows = deque()

    def add(self, elapsed, metrics):
        if elapsed >= self.warmup:
            self.rows.append((elapsed, metrics))
        self.prune(elapsed)

    def prune(self, elapsed):
        while self.rows and self.rows[0][0] < elapsed - self.window:
            self.rows.popleft()

    def points(self, metric, elapsed):
        samples = [(t, row[metric]) for t, row in self.rows if row.get(metric) is not None]
        if metric != "latency":
            return samples
        # Fit the tail of the round-trip distribution over non-overlapping time buckets.
        # The partial buckets at the edges can have a different sampling density.
        first_time = max(self.warmup, elapsed - self.window)
        buckets = {}
        for at, value in samples:
            start = int(at // LATENCY_BUCKET) * LATENCY_BUCKET
            if start >= first_time and start + LATENCY_BUCKET <= elapsed:
                buckets.setdefault(start, []).append(value)
        return [
            (start + LATENCY_BUCKET, sorted(values)[ceil(0.95 * len(values)) - 1])
            for start, values in buckets.items() if len(values) >= 2
        ]

    def has_enough_observations(self, points):
        return len(points) >= MIN_SAMPLES and points[-1][0] - points[0][0] >= self.min_span

    def threshold(self, metric, baseline):
        if metric == "rss":
            return min(baseline * self.limits["rss_percent"] / 100, self.limits["rss_mib"] * 1024)
        if metric == "disk":
            return self.limits["disk_mib"] * 1024 ** 2
        if metric == "latency":
            return baseline * self.limits["latency_percent"] / 100
        return self.limits[metric]

    def evaluate(self, elapsed):
        self.prune(elapsed)
        alarms = []
        for metric in ("rss", "fds", "threads", "disk", "latency"):
            points = self.points(metric, elapsed)
            if not self.has_enough_observations(points):
                continue
            values = [y for _, y in points]
            p = mann_kendall(values)
            if p >= P_LIMIT:
                continue
            # A one-time jump can look significant over the full window. Require
            # sustained growth on both sides of the time midpoint as well.
            midpoint = (points[0][0] + points[-1][0]) / 2
            halves = [[point for point in points if point[0] <= midpoint],
                      [point for point in points if point[0] > midpoint]]
            if not all(len(half) >= MIN_SAMPLES // 2
                       and mann_kendall([y for _, y in half]) < P_LIMIT
                       and theil_sen(half) > 0 for half in halves):
                continue
            slope = theil_sen(points)
            projection = slope * DAY
            baseline = median(values[:len(values) // 4])
            threshold = self.threshold(metric, baseline)
            if slope > 0 and projection > threshold:
                alarms.append({
                    "alarm": f"trend.{metric}",
                    "slope_per_s": slope,
                    "growth_per_24h": projection,
                    "threshold_per_24h": threshold,
                    "baseline": baseline,
                    "p_value": p,
                    "window": {"start_s": points[0][0], "end_s": points[-1][0],
                               "samples": len(points)},
                })
        return alarms
