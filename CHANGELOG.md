# Changelog

## 0.6.5 (unreleased)

- A query, dump, count, or running update that exceeds its time budget returns
  `Error::OverBudget` instead of `Error::Timeout`, retaining the existing remedy and budget
  in the message. Retry policies do not repeat it and circuit breakers do not count it.
  Updates still waiting for the write lock return `Timeout` because the wait may clear.
  Clients matching `Timeout` for an exhausted read budget should match `OverBudget` instead
  (ledger #4504, #4572).
