# Representative workloads (SRS-FUNC-022)

This directory holds the **built-in representative workload set** the SQT is
delivered with: one small synthetic workload per workload type of the ML Space
Profile. They are validated by the same rules as test specifications and are
**not requirements**: each carries a `workload_id` (`sqt.builtin.<type>`)
instead of a `requirement_uid`, so it never appears as a requirement row in the
traceability matrix. The files are embedded into the `sqt-reporter` binary at
build time (`include_str!` in `sqt-reporter/src/workloads/mod.rs`), so every
installed binary carries the set — the release tarball ships only the binary
plus licence, notice and README.

**These are synthetic placeholders.** Real APCO workloads (WP100) replace or
extend them; a project narrows the built-in set or adds its own files with
`workloads.extra` in `sqt-reporter.yaml` (same format, paths relative to the
configuration file).

## The six files

| File | `workload_id` | `use_case` | Inline input | `reference_outputs` | Constraints |
|---|---|---|---|---|---|
| `object_detection.yaml` | `sqt.builtin.object_detection` | `object_detection` | two image ids | per item: one `{label: car, x, y, w, h}` box | `ml.map >= 0.5`, `time.avg_ms <= 60s` |
| `image_classification.yaml` | `sqt.builtin.image_classification` | `image_classification` | two image ids | per item: `{label, confidence}` | `ml.accuracy >= 0.5`, `time.avg_ms <= 60s` |
| `pixel_segmentation.yaml` | `sqt.builtin.pixel_segmentation` | `pixel_segmentation` | two image ids | per item: a base64 2×2 PNG mask | `ml.iou >= 0.5`, `time.avg_ms <= 60s` |
| `classification.yaml` | `sqt.builtin.classification` | `classification` | two feature vectors | per item: `{label, confidence}` | `ml.accuracy >= 0.5`, `time.avg_ms <= 60s` |
| `regression.yaml` | `sqt.builtin.regression` | `regression` | two feature vectors | per item: one number | `ml.mse <= 1.0`, `time.avg_ms <= 60s` |
| `time_series_forecasting.yaml` | `sqt.builtin.time_series_forecasting` | `time_series_forecasting` | two series | per item: an array of numbers | `ml.mae <= 1.0`, `time.avg_ms <= 60s` |

The inputs are small inline JSON documents in the form
`{"workload_type": "<type>", "items": [ ... ]}`; each item is one input entry,
and the results must hold one entry per input entry. The thresholds are
deliberately lenient: the set checks that the ML-L loads each workload type,
executes it (exit code 0) and returns a valid result in the type's output shape
— accuracy of a real model is the project's own business.

## Running them

```yaml
# sqt-reporter.yaml
workloads:
  builtin: all                 # or a list, e.g. [regression, classification], or none
  extra:                       # the project's own workload files (same format)
    - ./workloads/apco/inference.yaml
```

`workloads` absent means `none`, so existing configurations are unchanged.
The run records, per workload, `loaded` (the binary started; the job did not
fail with the never-ran/`EXECUTION_ERROR` case), `executed` (job complete with
return code 0), `valid` (outputs parse as the output shape of the workload's
type, one entry per input entry) and its constraint outcomes, in the
`workloads` section of `report.json`, the PDF, the terminal summary and
per-workload evidence. A workload whose triple is not all true, or whose
constraints fail, fails the run (exit 1) like a failing specification.

The fixture binary `sqt-test-binary --read-input` (in `sqt-runner`) understands
the inline input above and prints a valid output for every workload type, which
is how the Docker end-to-end test runs `builtin: all` against the reference
Runner. `sqt-reporter schema workload` prints the workload file schema.
