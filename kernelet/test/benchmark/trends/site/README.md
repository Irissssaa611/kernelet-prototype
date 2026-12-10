# Benchmark dashboard

Static assets for the benchmark summary and historical trends. The generator copies these assets into the site root for main and into each branch's directory. Data and navigation links stay relative to that dashboard, so summary, trends and run selection remain within the same branch.

The summary shows separate workload-weighted geometric means for each benchmark suite, normalized to the selected run's Linux results. Each suite's coverage button lists its included and excluded metrics. There is no aggregate across suites; search and plot legend filters do not change the suite scores.
