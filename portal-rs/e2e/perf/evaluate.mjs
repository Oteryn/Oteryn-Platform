import { readFileSync } from 'node:fs';

export const budgets = JSON.parse(readFileSync(new URL('./budgets.json', import.meta.url)));

export function summarize(samples) {
  if (!samples.length || samples.some((ms) => !Number.isFinite(ms) || ms < 0)) {
    throw new Error('Expected nonempty, finite, nonnegative millisecond samples');
  }
  const sorted = [...samples].sort((a, b) => a - b);
  const rank = (fraction) => sorted[Math.ceil(fraction * sorted.length) - 1];
  return { count: sorted.length, p95: rank(0.95), p99: rank(0.99), max: sorted.at(-1) };
}

export function evaluate(metric, samples, baselineSamples) {
  const budget = budgets.metrics[metric];
  const observed = summarize(samples);
  const baseline = budget.baseline ? summarize(baselineSamples ?? []) : undefined;
  const limitMs = baseline ? baseline[budget.statistic] : budget.limitMs;
  const valueMs = observed[budget.statistic];
  const passed = budget.operator === '<' ? valueMs < limitMs : valueMs <= limitMs;
  return { observed, baseline, limitMs, valueMs, statistic: budget.statistic, operator: budget.operator, passed };
}
