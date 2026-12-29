# Pool fit: CPU and memory against what the servers have free — design

Amends `2026-12-28-pool-cpu-design.md` (ADR-077 amendment 3). Approved in
conversation on 2026-12-29.

## Intent

The CPU ceiling of amendment 3 is the largest server's *allocatable* CPU. A
CPU under it can still leave a pod Pending, because other pods already hold
part of that server, and the OS needs room the scheduler does not see (on k3s
allocatable ≈ capacity: the k3s server, kubelet and containerd are not pods).
A deployment then stalls mid-roll with its Config tab locked (ADR-050).

The person asked: check the total, what is already allocated and what is
free, guide the user with it, keep a safe margin for the OS, and guarantee the
CPU is not overrun — **and apply the same logic to memory**.

## Decisions (the person's)

- Margin kept for the OS on every server: **10%, at least 500m** of CPU.
- Memory follows the same logic: **10%**, with a minimum (below).
- Refuse what does not fit (it "guarantees" no overrun), and show the free
  room so the person can choose a value that fits.
- Replaces the "largest allocatable" ceiling in PR C and PR D (unpushed).

## Calls made while writing this up (mine, open to correction)

- **Memory minimum 1Gi**, not 512Mi: the k3s server, kubelet and containerd
  are not pods, so their memory is not in "requested", and together they pass
  512Mi.
- **Room per server** = allocatable − requested by every pod on it − margin,
  where margin = max(10% of allocatable, 500m CPU / 1Gi memory); saturating at
  0. Only servers a deployment can use count (`capacity::is_server`: Ready,
  schedulable, a Longhorn disk when Longhorn is the storage).
- **Fit is per pod, not per cluster total.** Every pod the request would
  start (`replicas` of each pool at its CPU request and memory, Dashboards at
  its CPU request and 512Mi) is placed greedily: largest CPU first, each on the
  server with the most free CPU among those with room for both its CPU and its
  memory. A pod with no such server fails the request, named by its pool.
  Zones' hard spread is not modelled (most-free placement spreads anyway).
- **Create:** every pod of the deployment. **Save:** only pools whose CPU,
  memory or replica count changes (and Dashboards when its CPU changes); each
  changed OpenSearch pool's current pods give their requests back to the
  servers they run on (the operator deletes a pod before it recreates it).
  Dashboards gets nothing back (its Deployment surges a new pod first).
- **Admin only.** A tenant never sees the servers (ADR-044); its quota check
  is a separate follow-up. When the servers cannot be listed, the check is
  skipped with a warning, not the request failed.
- **The per-field ceiling goes away.** `parse_cpu` keeps the floors; the fit
  check replaces the ceiling and covers typed and suggested CPU alike. The
  refusal is a 400 naming the pool, what it needs and the most any server has
  free.
- **The browser mirrors the check.** `cluster_capacity` carries each server's
  room (`rooms`) and the margin; the wizard and Config tab show the free room
  ("largest server X vCPU / Y GiB free, A vCPU / B GiB in all, 10% kept for
  the system") and run the same greedy fit, marking the failing pool and
  blocking Next / Save. Config does not know where a pool's pods run, so it
  gives a changed pool's old requests back to the largest rooms — optimistic;
  the server's exact check is the stop.

## Non-goals

A tenant's ResourceQuota check; letting a stalled deployment edit its CPU
(the ADR-050 lock); modelling zones' hard spread or anti-affinity; disk.
