"""Checks for the soak trend alarms using reproducible time series."""

import random
import unittest

from trend import HOUR, MINUTE, Trend, mann_kendall, theil_sen


class Trends(unittest.TestCase):
    def collect(self, metric, value_at, seconds=6 * HOUR):
        trend = Trend()
        alarms = []
        for t in range(0, seconds + 1, 10):
            trend.add(t, {metric: value_at(t)})
            if t % (15 * MINUTE) == 0:
                alarms.extend(trend.evaluate(t))
        return alarms

    def test_estimator_uses_elapsed_time_and_is_robust_to_an_outlier(self):
        self.assertEqual(theil_sen([(0, 2), (1, 4), (3, 8), (9, 20), (10, 99)]), 2)
        self.assertEqual(mann_kendall([5] * 30), 1)
        self.assertAlmostEqual(mann_kendall([0, 0, 1, 1, 2, 2]), 0.0288538, places=6)

    def test_six_hours_of_flat_noisy_data(self):
        rng = random.Random(43)
        self.assertEqual(self.collect("rss", lambda _: 20_000 + rng.gauss(0, 200)), [])

    def test_compressed_rss_fluctuation_does_not_alarm(self):
        # A brief fluctuation in RSS during a daemon soak, sampled in KiB.
        samples = [
            (157.597, 23584), (157.883, 23584), (158.200, 23584), (158.500, 23584),
            (158.833, 23584), (159.233, 23584), (159.550, 23584), (159.885, 23584),
            (160.183, 23584), (160.483, 23584), (160.850, 23584), (161.184, 23588),
            (161.553, 23588), (161.917, 23668), (162.333, 23668), (162.700, 23668),
            (162.983, 23668), (163.267, 23668), (163.600, 23668), (163.883, 23668),
            (164.164, 23668), (164.433, 23668), (164.717, 23668), (164.983, 23680),
            (165.317, 23680), (165.617, 23680), (165.883, 23688), (166.165, 23760),
            (166.433, 23760), (166.783, 23760), (167.083, 23760), (167.362, 23760),
            (167.633, 23760), (167.900, 23760), (168.217, 23760), (168.483, 23760),
            (168.767, 23760), (169.033, 23760), (169.334, 23760),
        ]
        trend = Trend(warmup=120 * 600, time_scale=600)
        for elapsed, rss in samples:
            trend.add(elapsed * 600, {"rss": rss})
        self.assertEqual(trend.evaluate(samples[-1][0] * 600), [])

    def test_sustained_fd_growth_alarms_at_both_scales(self):
        span = 90
        for scale in (1, 600):
            with self.subTest(scale=scale):
                trend = Trend(warmup=0, time_scale=scale)
                for elapsed in range(span):
                    trend.add(elapsed * scale, {"fds": 90 + elapsed})
                if scale > 1:
                    self.assertEqual(trend.evaluate((span - 1) * scale), [])

                trend.add(span * scale, {"fds": 90 + span})
                alarms = trend.evaluate(span * scale)
                self.assertEqual([alarm["alarm"] for alarm in alarms], ["trend.fds"])
                self.assertEqual(alarms[0]["slope_per_s"], 1 / scale)

    def test_rss_leak_alarms_inside_the_first_window(self):
        rng = random.Random(51)
        alarms = self.collect("rss", lambda t: 20_000 + t / MINUTE * 1024 + rng.gauss(0, 80))
        self.assertTrue(alarms)
        first = alarms[0]
        self.assertEqual(first["alarm"], "trend.rss")
        self.assertLessEqual(first["window"]["end_s"], 2 * HOUR)
        self.assertAlmostEqual(first["slope_per_s"], 1024 / MINUTE, delta=1)
        self.assertLess(first["p_value"], 0.01)

    def test_a_single_step_is_not_a_trend(self):
        self.assertEqual(self.collect("rss", lambda t: 20_000 + 32_000 * (t >= HOUR)), [])

    def test_log_rotation_sawtooth_is_not_a_trend(self):
        rng = random.Random(13)
        self.assertEqual(self.collect(
            "disk", lambda t: 1_000_000 + t % (23 * MINUTE) * 12_000 + rng.gauss(0, 500),
        ), [])

    def test_warmup_and_missing_samples_do_not_count(self):
        trend = Trend()
        for t in range(0, 15 * MINUTE):
            trend.add(t, {"fds": t})
        for t in range(15 * MINUTE, 15 * MINUTE + 29):
            trend.add(t, {"fds": t, "threads": None})
        self.assertEqual(trend.evaluate(t), [])
        trend.add(t + 1, {"fds": t + 1})
        self.assertEqual([a["alarm"] for a in trend.evaluate(t + 1)], ["trend.fds"])

    def test_latency_uses_p95_and_a_relative_threshold(self):
        def latency(t):
            return 0.001 + t * 1e-6 if t % 120 == 110 else 0.001

        self.assertTrue(self.collect("latency", latency))
        self.assertEqual(self.collect("latency", lambda t: 0.001 + t * 1e-10), [])


if __name__ == "__main__":
    unittest.main()
