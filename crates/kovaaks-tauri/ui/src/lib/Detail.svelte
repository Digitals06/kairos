<script lang="ts">
  import Chart from 'chart.js/auto'
  import { clearGoal, getBenchmarkDetail, goals, grindNext, launchBenchmark, launchScenario, reconcile, scenarioGlobal, setGoal, type BenchmarkDetail, type GrindNext, type ScenarioGlobal, type ScenarioGoal } from '../lib/api'
  // DTO type mirrors live in the generated bindings directory.
  import type { ReconcileDto } from './bindings/ReconcileDto'
  import RankBadge from './RankBadge.svelte'

  let {
    benchmarkId,
    onback,
    onanalytics,
  }: { benchmarkId: number; onback: () => void; onanalytics?: () => void } = $props()

  // --- detail payload --------------------------------------------------------
  let detail = $state<BenchmarkDetail | null>(null)
  let loadError = $state<string | null>(null)

  // Fetch keyed on the id only; detail/loadError writes stay untracked so the
  // effect never re-triggers itself.
  $effect(() => {
    const id = benchmarkId
    detail = null
    loadError = null
    let alive = true
    getBenchmarkDetail(id)
      .then((d) => {
        if (alive) detail = d
      })
      .catch((err) => {
        if (alive) loadError = String(err)
      })
    return () => {
      alive = false
    }
  })

  // --- formatting (stat values come straight from the card DTO) --------------
  function fmtScore(n: number): string {
    return n.toLocaleString(undefined, { maximumFractionDigits: 0 })
  }

  function fmtPct(n: number | null): string {
    return n === null ? '—' : `${n > 0 ? '+' : ''}${n.toFixed(1)}%`
  }

  function fmtDay(ts: number): string {
    return new Date(ts).toLocaleDateString(undefined, { month: 'short', day: 'numeric' })
  }

  // --- scenario table (API document order — same as evxl) ---------------------
  const scenarios = $derived(detail?.scenario_ranks ?? [])
  // 'document' = API order (evxl); 'weakest' = rank tier ascending, tiebroken
  // by the score gap to the scenario's next tier (closest-to-flip first).
  // Sort memory: the deep-page order persists across sessions per player
  // preference ("weakest first" is the common grind ordering).
  const SORT_KEY = 'kairos-scen-sort'
  const savedSort = localStorage.getItem(SORT_KEY)
  let scenSort: 'document' | 'weakest' | 'strongest' = $state(
    savedSort === 'weakest' || savedSort === 'strongest' ? savedSort : 'document',
  )

  $effect(() => {
    localStorage.setItem(SORT_KEY, scenSort)
  })
  const sortedScenarios = $derived.by(() => {
    const list = [...(detail?.scenario_ranks ?? [])]
    if (scenSort === 'document') return list
    const gapOf = (row: (typeof list)[number]): number => {
      const top = (row.rank_maxes ?? []).at(-1)
      return top === undefined ? Infinity : top - row.score
    }
    const dir = scenSort === 'weakest' ? 1 : -1
    return list.sort((a, b) => {
      if (a.scenario_rank !== b.scenario_rank) return dir * (a.scenario_rank - b.scenario_rank)
      return dir * (gapOf(a) - gapOf(b))
    })
  })
  // One scenario is ALWAYS selected (defaults to the first with data); the
  // chart and the stat cards both reflect it. When the payload changes
  // (different benchmark), reset to that benchmark's first scenario.
  let chartScope = $state('')

  $effect(() => {
    // reset when the detail payload identity changes
    const d = detail
    if (d && !d.scenario_history.some((s) => s.scenario === chartScope)) {
      chartScope = d.scenario_history.find((s) => s.points.length > 0)?.scenario
        ?? d.scenario_history[0]?.scenario
        ?? ''
    }
  })

  const historyOptions = $derived.by(() => {
    if (!detail) return []
    return detail.scenario_history
      .filter((s) => s.points.length > 0)
      .map((s) => ({ scenario: s.scenario, category: s.category, n: s.points.length }))
  })

  // Global board position of the scenario in scope (v0.5.0, opt-in). Fetched
  // on selection change, cached a day backend-side; hidden when the setting is
  // off (the command returns null) or when we have no rank on that board.
  let globalInfo = $state<ScenarioGlobal | null>(null)

  $effect(() => {
    const scenario = chartScope
    if (!scenario) {
      globalInfo = null
      return
    }
    let alive = true
    scenarioGlobal(scenario)
      .then((info) => {
        if (alive) globalInfo = info
      })
      .catch(() => {
        if (alive) globalInfo = null
      })
    return () => {
      alive = false
    }
  })

  function scopeTitle(): string {
    return chartScope ? `Score history — ${chartScope}` : 'Score history'
  }

  // --- stat cards follow the selected scenario --------------------------------
  const activeMetrics = $derived.by(() => {
    if (!detail || !chartScope) return null
    return detail.scenario_metrics?.[chartScope] ?? null
  })

  // Plateau/PB-progression summary of the selected scenario (both snapshot
  // + local series merged, backend-computed).
  const activeProgression = $derived.by(() => {
    if (!detail || !chartScope) return null
    const s = detail.scenario_history.find((h) => h.scenario === chartScope)
    if (!s || s.points.length < 2) return null
    return s.plateau
  })

  const pbCount = $derived.by(() => {
    if (!detail || !chartScope) return 0
    const s = detail.scenario_history.find((h) => h.scenario === chartScope)
    return s?.pb_points?.length ?? 0
  })

  // --- evxl-style rank threshold matrix ---------------------------------------
  // Each scenario row shows the score thresholds for every tier (from the
  // scenario's rank_maxes), colored by tier, with the achieved tiers shaded;
  // the score cell renders "score / top-threshold" like evxl's table.
  function wordWrap(name: string): string[] {
    const i = name.lastIndexOf(' ')
    return i > 0 ? [name.slice(0, i), name.slice(i + 1)] : [name]
  }

  function thresholdFor(rankMaxes: number[] | undefined, tierIdx: number): number | null {
    if (!rankMaxes || rankMaxes.length === 0) return null
    return tierIdx < rankMaxes.length ? rankMaxes[tierIdx] : null
  }

  function achievedIdx(row: { scenario_rank: number }): number {
    return row.scenario_rank - 1
  }

  async function copyName(name: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(name)
    } catch {
      /* clipboard unavailable in some webviews; non-fatal */
    }
  }

  // Score cells click-copy the raw score (no locale separators): the number
  // a player pastes into KovaaK's-focused tools or spreadsheet trackers.
  async function copyScore(score: number): Promise<void> {
    try {
      await navigator.clipboard.writeText(String(score))
    } catch {
      /* clipboard unavailable in some webviews; non-fatal */
    }
  }

  // --- main progress chart ----------------------------------------------------
  // Datasets: local CSV plays as an underlay scatter (magenta), then the
  // running-high step line, the 7-day rolling average, and the raw snapshot
  // line. Running high + rolling average are presentation-only series derived
  // from snapshot_history in TS; every plotted number originates from the DTO.
  // Chart.js canvas cannot parse CSS custom properties or color-mix(), so the
  // theme tokens are resolved to concrete colors at chart-build time.
  function cssColor(token: string): string {
    const probe = document.createElement('span')
    probe.style.color = token
    probe.style.display = 'none'
    document.body.appendChild(probe)
    const c = getComputedStyle(probe).color
    probe.remove()
    return c || '#888'
  }

  const isDark = document.documentElement.dataset.theme === 'basalt'
  // Chart palettes tuned per theme for legibility on stone (light) vs basalt
  // (dark): runs line in terracotta pigment (light) / torch-gold (dark);
  // running-high in deep laurel; grid as hairline, not full border tone.
  const CYAN = isDark ? cssColor('var(--accent-2)') : '#35617a'
  const MAGENTA = isDark ? cssColor('var(--accent)') : '#a8482b'
  const GREEN = isDark ? cssColor('var(--success)') : '#4b6b3c'
  const GREY = isDark ? cssColor('var(--muted)') : '#5a5142'
  const GRID = isDark ? cssColor('var(--border)') : '#d9cfba'
  const DAY_MS = 7 * 24 * 60 * 60 * 1000

  let lineCanvas: HTMLCanvasElement | undefined = $state()
  let grind = $state<GrindNext | null>(null)
  // Reconcile chip: local plays newer than the last API snapshot (unranked
  // activity). Hidden while the snapshot is current.
  let pending = $state<ReconcileDto | null>(null)

  // --- personal scenario goals (v0.6.0) -------------------------------------
  // Keyed by scenario name (goals never inherit across difficulties). The
  // backend resolves `best`/`done`/`days_left`; the row chip's gap text and
  // `done` flag therefore share one source: the merged all-time best
  // (snapshots + local plays), not the displayed snapshot score.
  let goalMap = $state<Record<string, ScenarioGoal>>({})
  let goalEditor = $state<{
    scenario: string
    target: string
    deadline: string
    error: string
  } | null>(null)
  let goalSaving = $state(false)

  async function loadGoals(): Promise<void> {
    try {
      const list = await goals()
      goalMap = Object.fromEntries(list.map((g) => [g.scenario, g]))
    } catch {
      goalMap = {}
    }
  }

  $effect(() => {
    // Reload whenever the benchmark (and therefore the scenario set) changes.
    benchmarkId
    void loadGoals()
  })

  function openGoal(scenario: string): void {
    const existing = goalMap[scenario]
    goalEditor = {
      scenario,
      target: existing ? String(existing.target) : '',
      deadline: existing?.deadline ?? '',
      error: '',
    }
  }

  function closeGoalEditor(): void {
    if (!goalSaving) goalEditor = null
  }

  async function saveGoal(): Promise<void> {
    const editor = goalEditor
    if (!editor || goalSaving) return
    const target = Number(editor.target)
    if (!Number.isFinite(target) || target <= 0) {
      editor.error = 'Enter a target score above zero.'
      return
    }
    const deadline = editor.deadline.trim()
    if (deadline && !/^\d{4}-\d{2}-\d{2}$/.test(deadline)) {
      editor.error = 'Deadline must look like 2026-12-01.'
      return
    }
    goalSaving = true
    try {
      const saved = await setGoal(editor.scenario, target, deadline || null)
      goalMap = { ...goalMap, [saved.scenario]: saved }
      goalEditor = null
    } catch (err) {
      editor.error = String(err)
    } finally {
      goalSaving = false
    }
  }

  async function removeGoal(): Promise<void> {
    const editor = goalEditor
    if (!editor || goalSaving) return
    goalSaving = true
    try {
      await clearGoal(editor.scenario)
      const next = { ...goalMap }
      delete next[editor.scenario]
      goalMap = next
      goalEditor = null
    } catch (err) {
      editor.error = String(err)
    } finally {
      goalSaving = false
    }
  }

  /** Points from the merged all-time best up to the target (rounded up). */
  function goalGap(g: ScenarioGoal): number {
    return Math.max(0, Math.ceil(g.target - g.best))
  }

  /** "12d left" / "today" / "overdue"; null for goals without a deadline. */
  function deadlineLabel(g: ScenarioGoal): string | null {
    if (!g.deadline || g.days_left === null) return null
    if (g.days_left < 0) return 'overdue'
    if (g.days_left === 0) return 'today'
    return `${g.days_left}d left`
  }

  // "What to grind next": engine-computed per-scenario targets for this benchmark.
  $effect(() => {
    const id = detail?.card.benchmark_id
    if (!id) {
      grind = null
      return
    }
    grindNext(id)
      .then((g) => (grind = g))
      .catch(() => (grind = null))
    // Reconcile chip: local plays newer than the last API snapshot (unranked
    // activity). Hidden while the snapshot is current.
    reconcile(id)
      .then((r) => (pending = r))
      .catch(() => (pending = null))
  })
  let lineChart: Chart | undefined

  $effect(() => {
    // Re-run the whole chart build whenever the theme flips (colors are
    // resolved per theme at build time).
    document.documentElement.dataset.theme
    const d = detail
    if (!d || !lineCanvas) return

    // Series: the selected scenario only (chart is always scenario-scoped).
    if (!chartScope) return
    const series = d.scenario_history.find((s) => s.scenario === chartScope)
    if (!series || series.points.length === 0) return
    // The backend owns the merged run history (local plays + non-echo
    // snapshot new-highs, same-run rule included) — points are plotted
    // verbatim. No client-side dedupe or merging happens here.
    const trend = series.points.map((p) => ({
      x: new Date(p.captured_at).getTime(),
      y: p.score,
      fromPlay: p.from_play,
    }))
    const seriesSource = series.source
    // Magenta dots mark play-sourced runs; hidden when every point is a
    // play (local-backed series — the cyan line already is those plays).
    const playPts = trend.filter((p) => p.fromPlay)
    const snapPts = trend.filter((p) => !p.fromPlay)
    const showPlayDots = snapPts.length > 0 && playPts.length > 0

    let high = -Infinity
    const highPts = trend.map((p) => ({ x: p.x, y: (high = Math.max(high, p.y)) }))
    // Sliding window (O(n)): trend is sorted, so two pointers track the
    // [p.x - DAY_MS, p.x] window without re-scanning the array per point.
    let left = 0
    let right = 0
    let sum = 0
    const rolling = trend.map((p, i) => {
      while (right < trend.length && trend[right].x <= p.x) {
        sum += trend[right].y
        right++
      }
      while (left < right && trend[left].x <= p.x - DAY_MS) {
        sum -= trend[left].y
        left++
      }
      return { x: p.x, y: right > left ? sum / (right - left) : 0 }
    })
    // Loop-invariant: sorted trend ⇒ first/last points bound the span.
    const span = trend.length > 1 ? trend[trend.length - 1].x - trend[0].x : 0

    lineChart = new Chart(lineCanvas, {
      type: 'line',
      data: {
        datasets: [
          {
            label: 'running high',
            data: highPts,
            stepped: 'before',
            borderColor: GREEN,
            // fill alpha is baked in because canvas can't do color-mix()
            backgroundColor: GREEN.startsWith('rgb') ? GREEN.replace('rgb(', 'rgba(').replace(')', ', 0.16)') : 'rgba(75, 107, 60, 0.16)',
            borderWidth: 1.5,
            pointRadius: 0,
            fill: true,
          },
          {
            label: '7-day avg',
            data: rolling,
            borderColor: GREY,
            borderWidth: 1.5,
            borderDash: [4, 4],
            pointRadius: 0,
            stepped: 'before',
          },
          {
            // Merged run line. Play-sourced points get a bigger magenta
            // marker (scriptable per-point color) — they sit exactly on the
            // line now that the backend owns the merge, so a separate
            // scatter dataset would paint under/over ambiguously.
            label: 'runs',
            data: trend,
            borderColor: CYAN,
            backgroundColor: CYAN,
            borderWidth: 2,
            pointRadius: (ctx) =>
              ctx.dataset.data[ctx.dataIndex]?.fromPlay ? 4 : 2.5,
            pointHoverRadius: 5,
            pointBackgroundColor: (ctx) =>
              ctx.dataset.data[ctx.dataIndex]?.fromPlay ? MAGENTA : CYAN,
            pointBorderColor: (ctx) =>
              ctx.dataset.data[ctx.dataIndex]?.fromPlay ? MAGENTA : CYAN,
            tension: 0.25,
          },
        ],
      },
      options: {
        responsive: true,
        maintainAspectRatio: false,
        color: GREY,
        interaction: { mode: 'nearest', intersect: false },
        scales: {
          x: {
            type: 'linear',
            grid: { color: GRID },
            ticks: {
              maxTicksLimit: 8,
              // Sub-day spans need clock labels — repeating "Sep 3" eight
              // times makes a 5-minute chart look like a full day.
              callback: (v) => {
                if (span < 20 * 3600 * 1000) {
                  return new Date(Number(v)).toLocaleTimeString([], {
                    hour: '2-digit',
                    minute: '2-digit',
                  })
                }
                return fmtDay(Number(v))
              },
            },
          },
          y: {
            grid: { color: GRID },
            ticks: { callback: (v) => Number(v).toLocaleString() },
          },
        },
        plugins: {
          legend: { labels: { color: GREY, boxWidth: 12 } },
          tooltip: {
            callbacks: {
              title: (items) =>
                items.length ? new Date(items[0].parsed.x).toLocaleString() : '',
              label: (item) =>
                `${item.dataset.label}: ${Math.round(item.parsed.y).toLocaleString()}`,
            },
          },
        },
      },
    })
    return () => {
      lineChart?.destroy()
      lineChart = undefined
    }
  })
</script>

<div class="detail">
  <div class="detail-topbar">
    <button class="btn" onclick={onback}>← Back</button>
    <span class="crumb muted">Overview / {detail?.card.benchmark_name ?? '…'}</span>
  </div>

  {#if loadError}
    <div class="empty-state panel">
      <p>Failed to load benchmark.</p>
      <p class="muted">{loadError}</p>
    </div>
  {:else if !detail}
    <div class="skeleton detail-skeleton"></div>
  {:else}
    <header class="detail-header panel">
      <div class="titles">
        <h2>{detail.card.benchmark_name}</h2>
        <span class="detail-difficulty">{detail.card.difficulty_name}</span>
      </div>
      <div class="head-actions">
        {#if pending?.has_pending}
          <span
            class="chip hot"
            title="Local plays newer than the last leaderboard sync — Sync Now to rank them"
          >
            {pending!.plays_since.length} unranked play{pending!.plays_since.length === 1 ? '' : 's'}
          </span>
        {/if}
        {#if detail.card.benchmark_id > 0}
          <button class="btn btn-small" title="Open this difficulty's shared scenario set in KovaaK's" onclick={() => detail && launchBenchmark(detail.card.benchmark_id)}>Launch in KovaaK's</button>
        {/if}
        {#if onanalytics}
          <!-- Registry and custom benches both carry per-scenario series now. -->
          <button class="btn btn-small" onclick={onanalytics}>All scenarios</button>
        {/if}
        <RankBadge tier={detail.card.rank} />
      </div>
    </header>

    {#if grind && !grind.complete}
      <section class="panel grind-panel">
        <h3>What to grind next</h3>
        <p class="grind-head">
          <span class="grind-current">{grind.currentRank}</span>
          <span class="grind-arrow">→</span>
          <span class="grind-next">{grind.nextRank}</span>
        </p>
        {#if grind.targets.length === 0 && grind.plan.length === 0}
          <p class="grind-note">
            No single-scenario path to the next rank — raise several scenarios
            together.
          </p>
        {:else if grind.targets.length === 0}
          <p class="grind-note">
            No single scenario gets you there — work down this step-by-step
            plan (all scores within each scenario's ladder):
          </p>
          <ul class="grind-list">
            {#each grind.plan.slice(0, 8) as t, i (i)}
              <li>
                <span class="grind-scenario">
                  {i + 1}. {t.scenario}
                </span>
                <span class="num grind-scores">
                  {t.currentScore.toLocaleString()} →
                  {t.targetScore.toLocaleString()}
                  <span class="grind-delta">
                    (+{t.delta.toLocaleString()})
                    {#if t.rungsCrossed > 1}
                      · {t.rungsCrossed} tiers
                    {/if}
                  </span>
                </span>
                <button class="grind-go btn-small" title="Launch this scenario in KovaaK's" onclick={() => launchScenario(t.scenario)}>GO</button>
              </li>
            {/each}
            {#if grind.plan.length > 8}
              <li class="grind-more">+{grind.plan.length - 8} more…</li>
            {/if}
          </ul>
        {:else}
          <ul class="grind-list">
            {#each grind.targets.slice(0, 5) as t (t.scenario)}
              <li>
                <span class="grind-scenario">{t.scenario}</span>
                <span class="num grind-scores">
                  {t.currentScore.toLocaleString()} →
                  {t.targetScore.toLocaleString()}
                  <span class="grind-delta">
                    (+{t.delta.toLocaleString()})
                    {#if t.rungsCrossed > 1}
                      · {t.rungsCrossed} tiers
                    {/if}
                    {#if t.cv !== null}
                      · spread {(t.cv * 100).toFixed(0)}%
                    {/if}
                    {#if t.plateaued}
                      · plateaued
                    {/if}
                  </span>
                </span>
                <button class="grind-go btn-small" title="Launch this scenario in KovaaK's" onclick={() => launchScenario(t.scenario)}>GO</button>
              </li>
            {/each}
            {#if grind.targets.length > 5}
              <li class="grind-more">+{grind.targets.length - 5} more…</li>
            {/if}
          </ul>
          <p class="grind-note">
            Minimal score per scenario to reach {grind.nextRank} (others held).
          </p>
        {/if}
      </section>
    {/if}

    {#if activeProgression}
      <div class="prog-chips">
        <span class="chip" class:hot={activeProgression.plateaued}>
          {activeProgression.plateaued ? '⚠ PLATEAUED' : '▲ progressing'}
        </span>
        <span class="chip">{pbCount} PB{pbCount === 1 ? '' : 's'}</span>
        <span class="chip">
          {activeProgression.days_since_pb >= 999 ? 'single sample' : `${Math.floor(activeProgression.days_since_pb)}d since PB`}
        </span>
        <span
          class="chip"
          class:warn={activeProgression.cv < 0.08}
          title="How steady your recent runs are — 0% means every run scored the same, higher = more up-and-down"
        >
          spread {(activeProgression.cv * 100).toFixed(0)}%
        </span>
      </div>
    {/if}
    <div class="stat-row">
      {#if activeMetrics}
        <div class="stat-card">
          <span class="stat-label">Avg Score</span>
          <span class="stat-value num">{fmtScore(activeMetrics.avg_score)}</span>
        </div>
        <div class="stat-card">
          <span class="stat-label">High Score</span>
          <span class="stat-value num">{fmtScore(activeMetrics.high_score)}</span>
        </div>
        <div class="stat-card">
          <span class="stat-label">Avg Improvement % (30d)</span>
          <span class="stat-value num" class:up={(activeMetrics.avg_improvement_pct ?? 0) > 0}>
            {fmtPct(activeMetrics.avg_improvement_pct)}
          </span>
        </div>
        <div class="stat-card">
          <span class="stat-label">High Improvement % (30d)</span>
          <span class="stat-value num" class:up={(activeMetrics.high_improvement_pct ?? 0) > 0}>
            {fmtPct(activeMetrics.high_improvement_pct)}
          </span>
        </div>
      {:else}
        <div class="stat-card">
          <span class="stat-label">Avg Score</span>
          <span class="stat-value num">{fmtScore(detail.card.avg_score)}</span>
        </div>
        <div class="stat-card">
          <span class="stat-label">High Score</span>
          <span class="stat-value num">{fmtScore(detail.card.high_score)}</span>
        </div>
        <div class="stat-card">
          <span class="stat-label">Avg Improvement % (30d)</span>
          <span class="stat-value num" class:up={(detail.card.avg_improvement_pct ?? 0) > 0}>
            {fmtPct(detail.card.avg_improvement_pct)}
          </span>
        </div>
        <div class="stat-card">
          <span class="stat-label">High Improvement % (30d)</span>
          <span class="stat-value num" class:up={(detail.card.high_improvement_pct ?? 0) > 0}>
            {fmtPct(detail.card.high_improvement_pct)}
          </span>
        </div>
      {/if}
    </div>


    {#if detail.snapshot_history.length === 0 && detail.plays.length === 0}
      <div class="empty-state panel">
        <p>
          {detail.card.benchmark_id < 0
            ? 'No plays recorded for these scenarios yet — scores come from your synced benchmarks and local CSV plays.'
            : 'No syncs yet — hit Sync Now.'}
        </p>
      </div>
    {:else}
      <section class="panel chart-panel">
        <div class="chart-head">
          <div class="chart-title">
            <h3>{scopeTitle()}</h3>
            {#if globalInfo}
              <span
                class="chip global-chip"
                title="Your position on this scenario's public leaderboard ({globalInfo.total.toLocaleString()} entries)"
              >
                #{globalInfo.rank.toLocaleString()} · top {globalInfo.percentile < 1
                  ? globalInfo.percentile.toFixed(2)
                  : globalInfo.percentile.toFixed(1)}%
              </span>
            {/if}
          </div>
          {#if historyOptions.length > 0}
            <select
              class="scope-select"
              bind:value={chartScope}
              aria-label="Select scenario"
            >
              {#each historyOptions as opt (opt.scenario)}
                <option value={opt.scenario}>{opt.scenario} ({opt.n})</option>
              {/each}
            </select>
          {/if}
        </div>
        <div class="chart-box">
          <canvas bind:this={lineCanvas}></canvas>
        </div>
      </section>
    {/if}

    <section class="panel table-panel">
      <div class="table-head">
        <h3>Scenarios</h3>
        <button
          class="btn btn-small"
          onclick={() => (scenSort =
            scenSort === 'document' ? 'weakest' : scenSort === 'weakest' ? 'strongest' : 'document')}
        >
          {scenSort === 'document' ? 'Sort: weakest' : scenSort === 'weakest' ? 'Sort: strongest' : 'Sort: order'}
        </button>
      </div>
      {#if sortedScenarios.length === 0}
        <p class="muted">No scenarios in the latest snapshot.</p>
      {:else}
        <div class="table-scroll">
          <table class="detail-table bench-table">
            <thead>
              <tr>
                <th class="scenario-col">Scenario</th>
                <th class="score-col">Score</th>
                <th class="lb-col r num">#</th>
                <th class="goal-col">Goal</th>
                {#each detail.rank_tiers as tier, i (tier.name)}
                  <th
                    class="rank-col num"
                    style={`color: ${tier.color};`}
                    title={`${tier.name} — score needed`}
                  >
                    {#each wordWrap(tier.name) as line, li (li)}
                      <span class="rank-header-line">{line}</span>
                    {/each}
                  </th>
                {/each}
              </tr>
            </thead>
            <tbody>
              {#each sortedScenarios as s (s.scenario)}
                {@const achieved = achievedIdx(s)}
                {@const top = thresholdFor(s.rank_maxes, s.rank_maxes.length - 1)}
                {@const goal = goalMap[s.scenario]}
                <tr>
                  <td class="scenario-col">
                    <span class="scenario-line">
                      <button
                        class="scenario-name"
                        title="Click to copy scenario name"
                        onclick={() => copyName(s.scenario)}
                      >{s.scenario}</button>
                      <button
                        class="scenario-launch"
                        title="Launch this scenario in KovaaK's"
                        aria-label={`Launch ${s.scenario}`}
                        onclick={() => launchScenario(s.scenario)}
                      >▶</button>
                    </span>
                  </td>
                  <td class="score-col num">
                    {#if s.score > 0}
                      <button
                        class="score-pair"
                        title="Click to copy the raw score"
                        onclick={() => copyScore(s.score)}
                      >
                        <span class="score-value">{s.score.toLocaleString(undefined, { maximumFractionDigits: 0 })}</span>
                        {#if top !== null}
                          <span class="slash">&nbsp;/&nbsp;</span>
                          <span class="num muted">{top.toLocaleString(undefined, { maximumFractionDigits: 0 })}</span>
                        {/if}
                      </button>
                    {:else}
                      <span class="muted">—</span>
                    {/if}
                  </td>
                  <td class="lb-col r num">
                    {#if s.leaderboard_rank > 0}
                      #{s.leaderboard_rank.toLocaleString()}
                    {:else}
                      <span class="muted">—</span>
                    {/if}
                  </td>
                  <td class="goal-col">
                    {#if goal}
                      <button
                        class="goal-chip"
                        class:done={goal.done}
                        title={goal.done
                          ? `Goal reached — target ${goal.target.toLocaleString()}`
                          : `Edit goal — target ${goal.target.toLocaleString()}`}
                        onclick={() => openGoal(s.scenario)}
                      >
                        {#if goal.done}
                          goal done
                        {:else}
                          {goalGap(goal).toLocaleString()} to goal
                        {/if}
                      </button>
                      {#if !goal.done && deadlineLabel(goal)}
                        <span
                          class="goal-days"
                          class:overdue={goal.days_left !== null && goal.days_left < 0}
                        >
                          {deadlineLabel(goal)}
                        </span>
                      {/if}
                    {:else}
                      <button
                        class="goal-add"
                        title="Set a personal target for this scenario"
                        onclick={() => openGoal(s.scenario)}
                      >+ goal</button>
                    {/if}
                  </td>
                  {#each detail.rank_tiers as tier, i (tier.name)}
                    {@const thr = thresholdFor(s.rank_maxes, i)}
                    {@const isAchieved = achieved >= i}
                    <td
                      class="rank-col num rank-cell"
                      class:achieved={isAchieved}
                      style={`color: ${tier.color}; ${isAchieved && thr !== null ? `background: ${tier.color}22;` : ''}`}
                      title={thr !== null ? `${tier.name}: ${thr.toLocaleString()}+ points` : `${tier.name}: no threshold`}
                    >
                      {#if thr !== null}
                        {thr.toLocaleString(undefined, { maximumFractionDigits: 0 })}
                      {:else}
                        <span class="muted">·</span>
                      {/if}
                    </td>
                  {/each}
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {/if}

  {#if grind && !grind.complete && (grind.targets.length > 0 || grind.plan.length > 0)}
    {@const nextTarget = grind.targets.length > 0 ? grind.targets[0] : grind.plan[0]}
    {@const nextGoal = goalMap[nextTarget.scenario]}
    <footer class="weakspot panel">
      <span class="weak-get">Next up</span>
      <span class="weak-name">{nextTarget.scenario}</span>
      {#if nextGoal}
        {@const nextDeadline = deadlineLabel(nextGoal)}
        <span
          class="weak-goal"
          class:done={nextGoal.done}
          class:overdue={nextGoal.days_left !== null && nextGoal.days_left < 0}
        >
          {#if nextGoal.done}
            goal done
          {:else}
            goal {nextGoal.target.toLocaleString(undefined, { maximumFractionDigits: 0 })}
            {#if nextDeadline}· {nextDeadline}{/if}
          {/if}
        </span>
      {/if}
      <span class="num weak-gap">+{nextTarget.delta.toLocaleString()} → {grind.nextRank}</span>
      <button class="grind-go" title="Launch this scenario in KovaaK's" onclick={() => launchScenario(nextTarget.scenario)}>GO</button>
    </footer>
  {/if}

  {#if goalEditor}
    <div class="goal-modal-wrap">
      <button
        class="goal-backdrop"
        aria-label="Close goal editor"
        onclick={closeGoalEditor}
      ></button>
      <div
        class="goal-modal panel"
        role="dialog"
        aria-modal="true"
        aria-labelledby="goal-modal-title"
      >
        <h3 id="goal-modal-title">Goal — {goalEditor.scenario}</h3>
        <label class="goal-field">
          <span>Target score</span>
          <input
            type="number"
            min="1"
            step="1"
            value={goalEditor.target}
            oninput={(e) => goalEditor && (goalEditor.target = e.currentTarget.value)}
          />
        </label>
        <label class="goal-field">
          <span>Deadline <em class="muted">(optional)</em></span>
          <input
            type="date"
            value={goalEditor.deadline}
            oninput={(e) => goalEditor && (goalEditor.deadline = e.currentTarget.value)}
          />
        </label>
        {#if goalEditor.error}
          <p class="goal-error">{goalEditor.error}</p>
        {/if}
        <div class="goal-actions">
          {#if goalMap[goalEditor.scenario]}
            <button class="btn btn-small goal-clear" disabled={goalSaving} onclick={removeGoal}>
              Clear goal
            </button>
          {/if}
          <span class="goal-spacer"></span>
          <button class="btn btn-small" disabled={goalSaving} onclick={closeGoalEditor}>
            Cancel
          </button>
          <button class="btn btn-small btn-accent" disabled={goalSaving} onclick={saveGoal}>
            Save goal
          </button>
        </div>
      </div>
    </div>
  {/if}
</div>

<style>
  .head-actions {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .weakspot {
    position: sticky;
    bottom: 12px;
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 14px;
    margin-top: 14px;
    z-index: 5;
  }
  .weakspot .weak-get {
    font-family: var(--font-display);
    font-size: 10px;
    letter-spacing: 0.14em;
    text-transform: uppercase;
    color: var(--muted);
  }
  .weakspot .weak-name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .weakspot .weak-gap {
    margin-left: auto;
    color: var(--accent);
  }

  /* --- personal scenario goals (v0.6.0) ---------------------------------- */
  .goal-col {
    min-width: 118px;
    text-align: left;
    white-space: nowrap;
  }

  .goal-chip {
    background: none;
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 2px 9px;
    font: inherit;
    font-size: 11px;
    color: var(--muted);
    cursor: pointer;
  }
  .goal-chip:hover {
    border-color: var(--accent-2);
    color: var(--accent-2);
  }
  /* A reached goal goes quiet: success tint, no urgency. */
  .goal-chip.done {
    color: var(--success);
    border-color: color-mix(in srgb, var(--success) 45%, transparent);
    opacity: 0.8;
  }

  .goal-days {
    display: block;
    margin-top: 2px;
    font-size: 10px;
    letter-spacing: 0.04em;
    color: var(--muted);
  }
  .goal-days.overdue {
    color: var(--accent);
  }

  .goal-add {
    background: none;
    border: none;
    padding: 0;
    font: inherit;
    font-size: 11px;
    color: var(--muted);
    cursor: pointer;
    opacity: 0.65;
  }
  .goal-add:hover {
    color: var(--accent-2);
    opacity: 1;
  }

  .weak-goal {
    font-size: 11px;
    letter-spacing: 0.04em;
    color: var(--muted);
  }
  .weak-goal.done {
    color: var(--success);
  }
  .weak-goal.overdue {
    color: var(--accent);
  }

  .goal-modal-wrap {
    position: fixed;
    inset: 0;
    z-index: 100;
    display: flex;
    align-items: center;
    justify-content: center;
  }
  .goal-backdrop {
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.45);
    border: none;
    cursor: default;
  }
  .goal-modal {
    position: relative;
    width: min(360px, 90vw);
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 18px;
  }
  .goal-modal h3 {
    margin: 0;
    font-size: 15px;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .goal-field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
    color: var(--muted);
  }
  .goal-field input {
    background: var(--bg, #0a0e14);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 7px 9px;
    font: inherit;
  }
  .goal-field input:focus {
    outline: none;
    border-color: var(--accent-2);
    box-shadow: var(--glow-accent-2);
  }
  .goal-error {
    margin: 0;
    font-size: 12px;
    color: var(--accent);
  }
  .goal-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .goal-spacer {
    flex: 1;
  }
  .goal-clear {
    color: var(--accent);
  }
</style>
