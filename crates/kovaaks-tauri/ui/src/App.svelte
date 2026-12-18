<script lang="ts">
import { listen } from '@tauri-apps/api/event'
  import { getCurrentWindow } from '@tauri-apps/api/window'
  import { onMount } from 'svelte'
  import {
    getProfile,
    getOverview,
    grindOverview,
  ingestStatus,
    refreshLocal,
    syncNow,
    rankChanges,
    getSettings,
    setSettings,
    updateStatus,
    checkUpdateNow,
    openReleasePage,
    quitApp,
    getBenchmarkDetail,
    toggleFavorite,
    takeOpenBenchmark,
    exportBackup,
    exportSeriesCsv,
    type BenchmarkCard,
    type PlayerProfile,
    type AppSettings,
    type UpdateStatus,
    weeklyReport,
    type WeeklyReport as WeeklyRep,
  } from './lib/api'
  import Setup from './lib/Setup.svelte'
  import BenchmarkCardView from './lib/BenchmarkCardView.svelte'
  import Detail from './lib/Detail.svelte'
  import Analytics from './lib/Analytics.svelte'
  import Coach from './lib/Coach.svelte'
  import Weekly from './lib/Weekly.svelte'
  import CustomBenchPanel from './lib/CustomBenchPanel.svelte'
  import ShareCard from './lib/ShareCard.svelte'
    import { humanError } from './lib/errors'
  import type { ThemeChoice } from './lib/nav.svelte'
  import { nav, themeState, applyTheme, loadTheme, openDetail, closeDetail, openAnalytics, closeAnalytics, showOverview, showSetup } from './lib/nav.svelte'

  // --- app flow state --------------------------------------------------------
    
  let profile = $state<PlayerProfile | null>(null)
  let cards = $state<BenchmarkCard[]>([])
  let searchQuery = $state('')
  /// Custom bench builder modal (v0.5.0).
  let customOpen = $state(false)
  /// Share card modal (v0.5.0).
  let shareOpen = $state(false)
  let loadingOverview = $state(false)
  let toast = $state<string | null>(null)
  let toastTimer: ReturnType<typeof setTimeout> | undefined

  function showToast(msg: string) {
    toast = msg
    clearTimeout(toastTimer)
    toastTimer = setTimeout(() => (toast = null), 5000)
  }

  // --- theme engine (Kairos identity: marble/basalt) — owned by lib/nav -----
  loadTheme()

  // --- frameless window controls (custom titlebar) ---------------------------
  const appWindow = getCurrentWindow()
  async function winMin() { await appWindow.minimize() }
  async function winToggle() {
    if (await appWindow.isMaximized()) { await appWindow.unmaximize() } else { await appWindow.maximize() }
  }
  async function winClose() { await appWindow.close() }

  // --- sync bar state --------------------------------------------------------
  let syncing = $state(false)
  let lastSyncedAt = $state<string | null>(null)

  const STALE_MS = 12 * 60 * 60 * 1000 // 12h

  // Ticks once a minute so the stale badge flips without a sync.
  let now = $state(Date.now())
  $effect(() => {
    const t = setInterval(() => (now = Date.now()), 60_000)
    return () => clearInterval(t)
  })

  // Live CSV watcher (backend): new local plays land -> refresh the current
  // view without any click. Strictly local; ranks still change on Sync Now.
  $effect(() => {
    let unlisten: (() => void) | undefined
    listen<{
      seen: number
      inserted: number
      session?: { plays: number; pbs: number; best_delta: number | null; best_scenario: string }
    }>('local-plays-updated', (e) => {
      if (e.payload.inserted > 0) {
        loadOverview()
        refreshLastSynced()
      }
      // Post-session summary: the watcher flags a >20 min idle gap, the toast
      // reports what the just-finished session earned. PBs only; a session
      // with none says so plainly.
      const s = e.payload.session
      if (s && s.plays > 0) {
        let msg: string
        if (s.pbs > 0 && s.best_delta !== null) {
          msg = `Session done: ${s.pbs} PB${s.pbs === 1 ? '' : 's'} across ${s.plays} play${s.plays === 1 ? '' : 's'}, best +${Math.round(s.best_delta)} (${s.best_scenario})`
        } else {
          msg = `Session done: ${s.plays} play${s.plays === 1 ? '' : 's'}, no PBs this time`
        }
        setTimeout(() => showToast(msg), 1200)
      }
    }).then((fn) => (unlisten = fn))
    return () => unlisten?.()
  })

  // Auto-sync on KovaaK's exit (backend quiet smart sync). Refresh only the
  // "last synced" badge — a background sync must not re-render the grid.
  $effect(() => {
    let unlisten: (() => void) | undefined
    listen<{ ok: number; failed: number }>('sync-quiet-finished', () => {
      refreshLastSynced()
    }).then((fn) => (unlisten = fn))
    return () => unlisten?.()
  })

  // A local play crossed a personal target (v0.6.0): plain-word toast only —
  // the detail/goals surfaces refresh on their own next load.
  $effect(() => {
    let unlisten: (() => void) | undefined
    listen<{ scenario: string; score: number; target: number }>('goal-reached', (e) => {
      const g = e.payload
      showToast(
        `Goal reached: ${Math.round(g.score)} on ${g.scenario} — target was ${Math.round(g.target)}`,
      )
    }).then((fn) => (unlisten = fn))
    return () => unlisten?.()
  })

  function refreshLastSynced() {
    ingestStatus()
      .then((s) => (lastSyncedAt = s.last_synced_at))
      .catch(() => {})
  }

  const isStale = $derived(
    lastSyncedAt !== null && now - new Date(lastSyncedAt).getTime() > STALE_MS,
  )

  function fmtLastSynced(): string {
    if (!lastSyncedAt) return 'never'
    const t = new Date(lastSyncedAt)
    const mins = Math.max(0, Math.floor((now - t.getTime()) / 60_000))
    if (mins < 1) return 'just now'
    if (mins < 60) return `${mins}m ago`
    const h = Math.floor(mins / 60)
    return `${h}h ${mins % 60}m ago`
  }

  async function doSync(deep: boolean) {
    if (syncing) return
    syncing = true
    try {
      const report = await syncNow(deep)
      refreshLastSynced()
      await loadOverview()
      if (report.failed > 0) {
        showToast(`Sync finished with ${report.failed} failure(s): ${report.errors[0] ?? ''}`)
      }
      // Rank-up/down surfacing: engine-computed diffs between the last two
      // snapshots per benchmark. Summary toast when several change at once.
      try {
        const changes = (await rankChanges()).filter((c) => c.curName || c.prevName)
        const ups = changes.filter((c) => c.improved)
        const downs = changes.filter((c) => !c.improved)
        if (ups.length === 1 && downs.length === 0) {
          const c = ups[0]
          showToast(`RANK UP — ${c.benchmarkName}: ${c.prevName || 'Unranked'} → ${c.curName}`)
        } else if (downs.length === 1 && ups.length === 0) {
          const c = downs[0]
          showToast(`${c.benchmarkName}: ${c.prevName} → ${c.curName}`)
        } else if (changes.length > 1) {
          const parts = changes.slice(0, 3).map((c) => `${c.benchmarkName} ${c.prevName || '—'}→${c.curName || '—'}`)
          const extra = changes.length - 3
          const dir = ups.length >= downs.length ? 'up' : 'down'
          showToast(`${changes.length} rank changes (${ups.length} ${dir}): ${parts.join(', ')}${extra > 0 ? ` +${extra} more` : ''}`)
        }
      } catch {
        /* rank diff is best-effort; never fail the sync toast path */
      }
    } catch (err) {
      showToast(humanError(err))
    } finally {
      syncing = false
    }
  }

  let refreshingLocal = $state(false)

  async function doRefreshLocal() {
    if (refreshingLocal) return
    refreshingLocal = true
    try {
      const status = await refreshLocal()
      refreshLastSynced()
      await loadOverview()
      showToast(`Local refresh: ${status.csv_inserted} new play(s) from ${status.csv_seen} CSV file(s)`)
    } catch (err) {
      showToast(humanError(err))
    } finally {
      refreshingLocal = false
    }
  }

  let exportingCsv = $state(false)
  let exporting = $state(false)
  async function doExportSeriesCsv() {
    if (exportingCsv) return
    exportingCsv = true
    try {
      const path = await exportSeriesCsv()
      showToast(`Series CSV written: ${path}`)
    } catch (err) {
      showToast(humanError(err))
    } finally {
      exportingCsv = false
    }
  }

  async function doExportBackup() {
    if (exporting) return
    exporting = true
    try {
      const path = await exportBackup()
      showToast(`Backup written: ${path}`)
    } catch (err) {
      showToast(humanError(err))
    } finally {
      exporting = false
    }
  }

  // --- settings dropdown -----------------------------------------------------
  let settingsOpen = $state(false)
  let closeToTray = $state(true)
  let launchWithKovaaks = $state(true)
  let showGlobalPercentiles = $state(false)
  let updateCheckEnabled = $state(true)
  let updateInfo = $state<UpdateStatus | null>(null)
  let checkingUpdate = $state(false)
  let deepScan = $state(false)
  // `deep` is a per-call flag on sync_now, not persisted server-side; map the
  // toggle onto the sync interval (0h = deep mode) so it survives restarts.
  let deepScanDirty = $state(true)
  let settingsEl: HTMLDivElement | undefined = $state()

  async function toggleSettings() {
    settingsOpen = !settingsOpen
    if (settingsOpen) {
      void loadUpdateStatus()
      void getSettings().then((s) => {
        closeToTray = s.close_to_tray
        launchWithKovaaks = s.launch_with_kovaaks
        showGlobalPercentiles = s.show_global_percentiles
        updateCheckEnabled = s.update_check_enabled
      })
    }
    if (settingsOpen && deepScanDirty) {
      try {
        const s = await getSettings()
        deepScan = s.sync_interval_hours === 0
        deepScanDirty = false
      } catch {
        /* keep current toggle state */
      }
    }
  }

  async function applyDeepScan(on: boolean) {
    deepScan = on
    try {
      const s: AppSettings = await getSettings()
      await setSettings({ ...s, sync_interval_hours: on ? 0 : Math.max(1, s.sync_interval_hours || 6) })
    } catch (err) {
      showToast(`Could not save settings: ${String(err)}`)
    }
  }

  async function loadUpdateStatus() {
    try {
      updateInfo = await updateStatus()
    } catch {
      /* update checks are supplementary; stay quiet */
    }
  }

  async function doCheckUpdate() {
    if (checkingUpdate) return
    checkingUpdate = true
    try {
      updateInfo = await checkUpdateNow()
    } catch {
      /* quiet: keep the last known state */
    } finally {
      checkingUpdate = false
    }
  }

  async function openRelease() {
    try {
      await openReleasePage()
    } catch {
      /* quiet: nothing to say if the browser refuses */
    }
  }

  // Jump-list Favorites and --open-benchmark launch flags ask for a detail
  // page. The backend queues the id and emits this event; whichever of the
  // boot path or this listener runs first consumes the queue exactly once.
  async function openPendingBenchmark() {
    try {
      const benchmarkId = await takeOpenBenchmark()
      if (benchmarkId !== null) {
        settingsOpen = false
        customOpen = false
        shareOpen = false
        closeAnalytics()
        openDetail(benchmarkId)
      }
    } catch {
      /* launch hints are best-effort */
    }
  }

  $effect(() => {
    let unlisten: (() => void) | undefined
    listen<number>('open-benchmark', () => {
      void openPendingBenchmark()
    }).then((fn) => (unlisten = fn))
    return () => unlisten?.()
  })

  function onWindowClick(e: MouseEvent) {
    if (settingsOpen && settingsEl && !settingsEl.contains(e.target as Node)) {
      settingsOpen = false
    }
  }

  // Stoa keyboard navigation: arrows walk the card order (the grid's DOM
  // order), Enter expands/or opens via the card's own header semantics, Esc
  // backs out of the detail, f toggles the favorite. Only active on the stoa
  // screen and when a text field isn't focused.
  function stoaCards(): HTMLElement[] {
    return Array.from(document.querySelectorAll('.grid article > header[role="button"]'))
  }

  function onWindowKey(e: KeyboardEvent) {
    const target = e.target as HTMLElement
    if (target && /input|textarea|select/i.test(target.tagName)) return
    if (settingsOpen) return
    if (nav.selectedBenchmarkId !== null || nav.analyticsBenchmarkId !== null) {
      if (e.key === 'Escape') {
        if (nav.analyticsBenchmarkId !== null) closeAnalyticsAndReload()
        else closeDetail()
      }
      return
    }
    const cards = stoaCards()
    if (cards.length === 0) return
    const focused = document.activeElement as HTMLElement | null
    const currentIndex =
      focused && focused.matches('article > header[role="button"]')
        ? cards.indexOf(focused.closest('header[role="button"]') as HTMLElement)
        : focused?.closest('article')?.querySelector('header[role="button"]')
          ? cards.indexOf(focused.closest('article')!.parentElement!.querySelector('header') as HTMLElement)
          : -1
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault()
      const step = e.key === 'ArrowDown' ? 1 : -1
      const next = currentIndex === -1 ? (step === 1 ? 0 : cards.length - 1) : Math.min(cards.length - 1, Math.max(0, currentIndex + step))
      cards[next]?.focus()
      cards[next]?.scrollIntoView({ block: 'nearest' })
    } else if (e.key === 'Enter' && currentIndex >= 0) {
      // The header's own click handler (expand or open) handles it; the
      // keyboard activation on role=button already fires click for Enter.
    } else if (e.key === 'f' && currentIndex >= 0) {
      const articleEl = cards[currentIndex].closest('article')
      // The favourite button is the first .fav-btn in the card.
      const fav = articleEl?.querySelector('button.fav-btn') as HTMLButtonElement | null
      fav?.click()
    }
  }

  // --- data loading ----------------------------------------------------------

  // Card order: favorited benchmarks pinned on top, then alphabetical.
  // Single comparator shared by initial load and local favorite toggles
  // so a reload can never silently drop pins to the bottom of the list.
  function sortCards<T extends { is_favorite: boolean; benchmark_name: string }>(
    list: T[],
  ): T[] {
    return [...list].sort(
      (a, b) =>
        (b.is_favorite ? 1 : 0) - (a.is_favorite ? 1 : 0) ||
        a.benchmark_name.localeCompare(b.benchmark_name),
    )
  }

  let weekly = $state<WeeklyRep | null>(null)

  async function loadOverview() {
    loadingOverview = true
    try {
      cards = sortCards(await getOverview())
      void loadGrindChips()
      try {
        weekly = await weeklyReport()
      } catch (e) {
        // Non-fatal: frieze stays hidden; daily cache may still be computing.
        setTimeout(() => weeklyReport().then((r) => (weekly = r)).catch(() => {}), 4000)
      }
    } catch (err) {
      showToast(`Failed to load overview: ${String(err)}`)
    } finally {
      loadingOverview = false
    }
  }

  /** Phase-2 chips: grind-engine summaries arrive after first paint so the
   * grid never queues behind the per-scenario binary searches. */
  let grindChipsGeneration = 0
  async function loadGrindChips() {
    // A stale chips payload must never land on cards painted by a newer
    // overview: bump the generation before the await and drop the merge if
    // another load started meanwhile (same guard as CustomBenchPanel).
    const gen = ++grindChipsGeneration
    try {
      const chips = await grindOverview()
      if (gen !== grindChipsGeneration) return
      const byId = new Map(chips.map((c) => [c.benchmark_id, c]))
      cards = cards.map((card) => ({
        ...card,
        variants: card.variants.map((v) => {
          const chip = byId.get(v.benchmark_id)
          return chip ? { ...v, runs_to_next: chip.runs_to_next, plateaued: chip.plateaued } : v
        }),
      }))
    } catch {
      /* chips are supplementary; a retry happens with the next sync */
    }
  }

  onMount(async () => {
    void loadUpdateStatus()
    void openPendingBenchmark()
    try {
      profile = await getProfile()
    } catch (err) {
      showToast(String(err))
      showSetup()
      return
    }
    if (!profile) {
      showSetup()
      return
    }
    showOverview()
    refreshLastSynced()
    loadOverview()
    // Auto-sync on launch: smart-sync keeps it cheap when nothing changed
    // (no new CSVs -> only stale rows probed). Fire-and-forget; failures
    // surface through the sync toast path.
    // Auto-sync AFTER the first grid paints: launch paint must never queue
    // behind sync work (get_overview + sync contend on the store mutex).
    setTimeout(() => void doSync(false), 4000)
  })

  function onConnected(p: PlayerProfile) {
    profile = p
    showOverview()
    refreshLastSynced()
    loadOverview()
    void openPendingBenchmark()
  }

  // --- detail drill-down (client-side state, no router lib) -------------------
    // Scenario analytics view (all scenarios of one benchmark on one tablet).
  
  // --- search filter + favorites ----------------------------------------------
  // Benchmark-type filter (evxl-style tabs): empty selection = show all.
  const ALL_TYPES = [
    'Mixed',
    'Tracking',
    'Static',
    'Clicking',
    'Ground',
    'Precise',
    'Smooth',
    'Micro',
    'Dynamic',
    'Reactive',
    'Evasive',
    'Switching',
    'Custom',
  ] as const
  let activeTypes = $state<string[]>([])

  function toggleType(ty: string) {
    activeTypes = activeTypes.includes(ty)
      ? activeTypes.filter((x) => x !== ty)
      : [...activeTypes, ty]
  }

  const filteredCards = $derived.by(() => {
    const q = searchQuery.trim().toLowerCase()
    return cards.filter((c) => {
      if (q && !c.benchmark_name.toLowerCase().includes(q)) return false
      if (
        activeTypes.length > 0 &&
        !c.benchmark_types.some((ty) => activeTypes.includes(ty))
      )
        return false
      return true
    })
  })

  let orderPending = $state(false)
  let orderTimer = $state<number | undefined>(undefined)
  async function toggleFavoriteLocal(benchmarkId: number) {
    try {
      const nowFavorite = await toggleFavorite(benchmarkId)
      const card = cards.find((c) => c.benchmark_id === benchmarkId)
      if (card) card.is_favorite = nowFavorite
      // Inline tick: the star flips in place; the favorites-first reorder
      // waits for the settle timer (or the chip click) so a quick
      // un-favourite does not yank the sheet mid-click.
      orderPending = true
      clearTimeout(orderTimer)
      orderTimer = setTimeout(() => {
        cards = sortCards(cards)
        orderPending = false
      }, 2500) as unknown as number
    } catch (err) {
      showToast(humanError(err))
    }
  }

  function closeAnalyticsAndReload() {
    closeAnalytics()
    loadOverview()
  }
</script>

<svelte:window onclick={onWindowClick} onkeydown={onWindowKey} />

{#if nav.screen === 'loading'}
  <div class="boot">
    <h1 class="boot-logo display">ΚΑΙΡΟΣ</h1>
  </div>
{:else if nav.screen === 'setup'}
  <Setup onconnected={onConnected} />
{:else if profile}
  <div class="app">
    <header class="topbar" data-tauri-drag-region>
      <h1 class="logo">KAIROS</h1>

      <div class="profile-chip" title={profile.steam_id}>
        {#if profile.avatar_url}
          <img src={profile.avatar_url} alt="" referrerpolicy="no-referrer" />
        {:else}
          <span class="avatar-fallback">{profile.persona.slice(0, 1).toUpperCase()}</span>
        {/if}
        <span class="persona">{profile.persona}</span>
      </div>

      <div class="sync-cluster">
        <span class="last-synced num" class:stale={isStale}>
          {fmtLastSynced()}{#if isStale}<span class="stale-badge">STALE</span>{/if}
        </span>
        {#if orderPending}
          <button
            class="btn btn-small"
            title="Favorites reordered on next refresh — click to apply now"
            onclick={() => {
              clearTimeout(orderTimer)
              cards = sortCards(cards)
              orderPending = false
            }}
          >Order updated ✓</button>
        {/if}
        <button class="btn btn-accent" onclick={() => doSync(deepScan)} disabled={syncing}>
          {#if syncing}
            <span class="spinner" aria-hidden="true"></span>
          {/if}
          {syncing ? 'Syncing…' : 'Sync Now'}
        </button>

        <button class="btn" onclick={() => doRefreshLocal()} disabled={refreshingLocal}>
          {#if refreshingLocal}
            <span class="spinner" aria-hidden="true"></span>
          {/if}
          {refreshingLocal ? 'Scanning…' : 'Refresh Local'}
        </button>

        <div class="settings-wrap" bind:this={settingsEl}>
          <button
            class="btn icon-btn"
            aria-label="Settings"
            aria-expanded={settingsOpen}
            onclick={toggleSettings}
          >
            <span class="gear-glyph" aria-hidden="true"></span>
          </button>
          {#if settingsOpen}
            <div class="dropdown panel">
              <label class="row">
                <span>Check everything at launch<br /><small>Refresh every benchmark from the leaderboard, even unchanged ones — slower, use it to fix odd ranks. Leave off for the quick daily check.</small></span>
                <input
                  type="checkbox"
                  checked={deepScan}
                  onchange={(e) => applyDeepScan(e.currentTarget.checked)}
                />
              </label>
              <label class="row">
                <span>Keep running in the tray<br /><small>Leave this off and closing the window quits Kairos. Turn it on to keep the app (and its stats watcher) alive in the background when you close; the tray icon restores it, and Quit there always exits.</small></span>
                <input
                  type="checkbox"
                  checked={closeToTray}
                  onchange={async (e) => {
                    const on = e.currentTarget.checked
                    closeToTray = on
                    const s: AppSettings = await getSettings()
                    await setSettings({ ...s, close_to_tray: on })
                  }}
                />
              </label>
              <label class="row">
                <span>Launch KovaaK's from the tray<br /><small>Adds a "Launch KovaaK's" item to the tray menu, one click into the game.</small></span>
                <input
                  type="checkbox"
                  checked={launchWithKovaaks}
                  onchange={async (e) => {
                    const on = e.currentTarget.checked
                    launchWithKovaaks = on
                    const s: AppSettings = await getSettings()
                    await setSettings({ ...s, launch_with_kovaaks: on })
                  }}
                />
              </label>
              <label class="row">
                <span>Show global percentiles<br /><small>Adds your public leaderboard position to a scenario when you open its chart. This is the only feature that asks KovaaK's about anyone but you; board sizes are cached for a day.</small></span>
                <input
                  type="checkbox"
                  checked={showGlobalPercentiles}
                  onchange={async (e) => {
                    const on = e.currentTarget.checked
                    showGlobalPercentiles = on
                    const s: AppSettings = await getSettings()
                    await setSettings({ ...s, show_global_percentiles: on })
                  }}
                />
              </label>
              <div class="row">
                <span>
                  {#if updateInfo?.update_available}
                    New version available — {updateInfo?.latest_version}<br />
                    <small>You're running {updateInfo?.current_version}. The release page has the download; Kairos never installs anything on its own.</small>
                  {:else}
                    Kairos {updateInfo?.current_version ?? ''}<br />
                    <small>Updates are read-only here — when one exists, Kairos points you at the release page.</small>
                  {/if}
                </span>
                {#if updateInfo?.update_available}
                  <button class="btn btn-small" onclick={openRelease}>See release page</button>
                {:else}
                  <button class="btn btn-small" onclick={doCheckUpdate} disabled={checkingUpdate}>
                    {checkingUpdate ? 'Checking…' : 'Check now'}
                  </button>
                {/if}
              </div>
              <label class="row">
                <span>Check for Kairos updates<br /><small>Asks GitHub once a day (and when you press Check now) whether a newer version is out. Turn it off to keep Kairos fully offline.</small></span>
                <input
                  type="checkbox"
                  checked={updateCheckEnabled}
                  onchange={async (e) => {
                    const on = e.currentTarget.checked
                    updateCheckEnabled = on
                    const s: AppSettings = await getSettings()
                    await setSettings({ ...s, update_check_enabled: on })
                  }}
                />
              </label>
              <button class="btn" onclick={() => doExportBackup()} disabled={exporting}>
                {exporting ? 'Exporting…' : 'Export backup…'}
              </button>
              <button class="btn" onclick={() => doExportSeriesCsv()} disabled={exportingCsv}>
                {exportingCsv ? 'Exporting…' : 'Export scores (CSV)…'}
              </button>
              <button class="btn" onclick={() => quitApp()}>
                Quit Kairos
              </button>
            <div class="theme-row" role="radiogroup" aria-label="Theme">
              <span class="theme-label">Theme</span>
              {#each ['marble', 'system', 'basalt'] as it (it)}
                <button
                  class="theme-opt"
                  class:active={themeState.choice === it}
                  onclick={() => { themeState.choice = it; applyTheme() }}
                >
                  {it === 'marble' ? 'Marble' : it === 'basalt' ? 'Basalt' : 'System'}
                </button>
              {/each}
            </div>
            </div>
          {/if}
        </div>
      </div>
    
        <div class="win-controls" role="group" aria-label="Window controls">
          <button class="win-btn" onclick={winMin} aria-label="Minimize"><span class="g g-min"></span></button>
          <button class="win-btn" onclick={winToggle} aria-label="Maximize"><span class="g g-max"></span></button>
          <button class="win-btn close" onclick={winClose} aria-label="Close"><span class="g g-close"></span></button>
        </div>
      </header>

    <main>
      {#if nav.selectedBenchmarkId === null}
        <header class="pediment display">
          <span class="roof" aria-hidden="true"></span>
          <span class="cornice" aria-hidden="true"></span>
          <h1 class="gable">ΚΑΙΡΟΣ</h1>
          <p class="epigraph"><small>καιρός — the opportune moment</small></p>
          <span class="meander" aria-hidden="true"></span>
        </header>

      {/if}
      {#if nav.analyticsBenchmarkId !== null}
        <Analytics benchmarkId={nav.analyticsBenchmarkId} onback={closeAnalyticsAndReload} />
      {:else if nav.selectedBenchmarkId !== null}
        <Detail
          benchmarkId={nav.selectedBenchmarkId}
          onback={closeDetail}
          onanalytics={() => openAnalytics(nav.selectedBenchmarkId)}
        />
      {:else}
        <Weekly shared={weekly} />
        <Coach />
        {#if customOpen}
          <CustomBenchPanel onclose={() => (customOpen = false)} onsaved={() => loadOverview()} />
        {/if}
        {#if shareOpen}
          <ShareCard weekly={weekly} {cards} onclose={() => (shareOpen = false)} />
        {/if}
        <div class="search-row">
          <input
            class="search-input"
            type="text"
            placeholder="Filter benchmarks…"
            bind:value={searchQuery}
          />
          <button class="btn btn-small" onclick={() => (customOpen = true)}>+ Custom bench</button>
          <button class="btn btn-small" title="Compose a card to paste into Discord" onclick={() => (shareOpen = true)}>Share card</button>
          {#if searchQuery || activeTypes.length > 0}
            <button
              class="btn btn-small"
              onclick={() => {
                searchQuery = ''
                activeTypes = []
              }}>clear</button
            >
          {/if}
        </div>
        <div class="type-tabs">
          {#each ALL_TYPES as ty (ty)}
            <button
              class="type-tab"
              class:active={activeTypes.includes(ty)}
              onclick={() => toggleType(ty)}>{ty}</button
            >
          {/each}
        </div>
        {#if filteredCards.length === 0}
          <div class="empty panel">
            <p>
              No benchmarks match “{searchQuery}”{activeTypes.length > 0
                ? ` in ${activeTypes.join(', ')}`
                : ''}.
            </p>
          </div>
        {:else}
          <h2 class="section-title display">Stoa <span>στοά — the colonnade of benchmarks</span></h2>
          <div class="grid">
            {#each filteredCards as card (card.benchmark_id)}
              <BenchmarkCardView
                {card}
                onclick={() => openDetail(card.benchmark_id)}
                onselectvariant={(id) => openDetail(id)}
                ontogglefavorite={() => toggleFavoriteLocal(card.benchmark_id)}
              />
            {/each}
          </div>
        {/if}
      {/if}
    </main>
  </div>
{/if}

{#if toast}
  <div class="toast" role="alert">{toast}</div>
{/if}

<style>
  .boot {
    min-height: 100vh;
    display: grid;
    place-items: center;
  }

  .pediment {
    position: relative;
    text-align: center;
    padding: 54px 0 10px;
    margin-bottom: 8px;
  }

  .pediment .roof {
    position: absolute;
    left: -6px;
    right: -6px;
    top: 0;
    height: clamp(44px, 6.5vw, 68px);
    background: linear-gradient(180deg, var(--panel-raised), var(--chrome));
    clip-path: polygon(50% 0, 100% 100%, 0 100%);
    filter: drop-shadow(0 2px 0 color-mix(in srgb, var(--text) 16%, transparent));
  }

  .pediment .cornice {
    position: absolute;
    left: 2px;
    right: 2px;
    top: clamp(44px, 6.5vw, 68px);
    height: 3px;
    background: linear-gradient(90deg, transparent, var(--border-strong) 12%, var(--border-strong) 88%, transparent);
  }

  .pediment .gable {
    position: relative;
    font-size: 34px;
    font-weight: 900;
    letter-spacing: 0.24em;
    color: var(--accent);
    margin: 0;
    font-family: var(--font-display);
  }

  .pediment .epigraph {
    margin: 4px 0 8px;
  }

  .pediment .epigraph small {
    font-family: var(--font-serif);
    font-size: 13px;
    font-style: italic;
    text-transform: none;
    letter-spacing: 0.06em;
    color: var(--muted);
  }

  .pediment .meander {
    height: 10px;
    width: min(560px, 92%);
    margin: 0 auto;
    background: var(--meander);
    opacity: 0.55;
  }

  .logo { display: none; }

  .boot-logo {
    font-family: var(--font-display);
    font-size: 34px;
    font-weight: 900;
    letter-spacing: 0.2em;
    color: var(--accent);
  }

    .app {
    max-width: 1280px;
    margin: 0 auto;
    padding: 0 24px 40px;
  }

  /* --- top bar -------------------------------------------------------------- */
  .topbar {
    display: flex;
    align-items: center;
    gap: 18px;
    padding: 16px 14px;
    margin: 0 -14px 20px;          /* band stretch into the chrome zone */
    background: var(--chrome);
    border-bottom: 1px solid var(--border-strong);
    box-shadow: 0 1px 0 color-mix(in srgb, var(--text) 5%, transparent);
  }

  .profile-chip {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 12px 4px 4px;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 999px;
  }

  .profile-chip img,
  .avatar-fallback {
    width: 26px;
    height: 26px;
    border-radius: 50%;
    object-fit: cover;
  }

  .avatar-fallback {
    display: grid;
    place-items: center;
    background: var(--panel-raised);
    border: 1px solid var(--accent-2);
    color: var(--accent-2);
    font-weight: 700;
  }

  .persona {
    max-width: 160px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .sync-cluster {
    margin-left: auto;
    display: flex;
    align-items: center;
    gap: 12px;
  }

  .last-synced {
    font-size: 11px;
    color: var(--muted);
  }

  .last-synced.stale {
    color: var(--warn, #a06b2e);
  }

  .stale-badge {
    margin-left: 6px;
    padding: 1px 6px;
    border: 1px solid var(--warn, #a06b2e);
    border-radius: 6px;
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.1em;
  }

  .spinner {
    width: 12px;
    height: 12px;
    border: 2px solid color-mix(in srgb, var(--accent) 30%, transparent);
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  .icon-btn {
    padding: 8px 10px;
  }

  .settings-wrap {
    position: relative;
  }

  .dropdown {
    position: absolute;
    right: 0;
    top: calc(100% + 8px);
    width: 260px;
    padding: 12px;
    z-index: 100;
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.5);
  }

  .dropdown .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    cursor: pointer;
  }

  .dropdown small {
    color: var(--muted);
    font-weight: 400;
  }

  .dropdown input {
    accent-color: var(--accent);
    width: 16px;
    height: 16px;
  }

  /* --- search ---------------------------------------------------------------- */
  .type-tabs {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 10px 0 14px;
  }
  .type-tab {
    font: inherit;
    font-size: 12px;
    padding: 6px 14px;   /* ≥30px tall tap target */
    border-radius: 999px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--muted);
    cursor: pointer;
    transition:
      color 0.15s,
      border-color 0.15s,
      background 0.15s;
  }
  .type-tab:hover {
    color: var(--foreground);
  }
  .type-tab.active {
    color: var(--background);
    background: var(--accent);
    border-color: var(--accent);
    font-weight: 600;
  }
  .search-row {
    display: flex;
    gap: 8px;
    align-items: center;
    margin-bottom: 16px;
  }

  .search-input {
    flex: 1;
    max-width: 420px;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 9px 14px;
    font-size: 13px;
  }

  .search-input::placeholder {
    color: var(--muted);
  }

  .search-input:focus {
    outline: none;
    border-color: var(--accent-2);
    box-shadow: 0 0 10px rgba(0, 229, 255, 0.25);
  }

  /* --- grid ------------------------------------------------------------------ */
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(300px, 1fr));
    gap: 14px;
    align-items: start;   /* expanding a tablet must not stretch its row-mates */
  }

  .empty {
    padding: 40px;
    text-align: center;
  }

  .empty .muted {
    color: var(--muted);
  }

  /* settings as ancient coin-boss wheel: ring + center hub dot */
  :global(.gear-glyph) {
    position: relative;
    display: block;
    width: 14px;
    height: 14px;
  }
  :global(.gear-glyph)::before {
    content: '';
    position: absolute;
    inset: 0;
    border: 1.5px solid currentColor;
    border-radius: 50%;
    box-shadow:
      0 0 0 2px transparent,
      0 -3px 0 -1px currentColor, 0 3px 0 -1px currentColor,
      -3px 0 0 -1px currentColor, 3px 0 0 -1px currentColor,
      -2px 2px 0 -1.5px currentColor, 2px -2px 0 -1.5px currentColor,
      2px 2px 0 -1.5px currentColor, -2px -2px 0 -1.5px currentColor;
  }
  :global(.gear-glyph)::after {
    content: '';
    position: absolute;
    top: 50%;
    left: 50%;
    width: 4px;
    height: 4px;
    transform: translate(-50%, -50%);
    background: currentColor;
    border-radius: 50%;
  }

  /* frameless window: titlebar merges with the app chrome */
  .win-controls {
    display: flex;
    gap: 4px;
    margin-left: auto;
  }

  .win-btn {
    width: 34px;
    height: 26px;
    display: grid;
    place-items: center;
    border: 1px solid var(--border-strong);
    outline: 1px solid var(--border);
    outline-offset: 1px;
    border-radius: var(--radius);
    background: linear-gradient(180deg, var(--panel-raised), var(--panel));
    color: var(--muted);
    box-shadow: 0 1px 0 color-mix(in srgb, var(--text) 8%, transparent) inset;
  }

  .win-btn:hover {
    color: var(--accent);
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--accent) 12%, transparent);
  }

  .win-btn.close:hover {
    color: var(--danger);
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--danger) 14%, transparent);
  }

  .g { display: block; position: relative; filter: drop-shadow(0 0.5px 0.5px color-mix(in srgb, var(--text) 25%, transparent)); }
  .g::before, .g::after {
    content: '';
    position: absolute;
    background: currentColor;
    border-radius: 0.5px;
  }
  /* minimize — a single carved underside bar (larger, bevel-tipped) */
  .g-min { width: 12px; height: 12px; }
  .g-min::before {
    bottom: 2px; left: 0.5px;
    width: 11px; height: 2.5px;
    clip-path: polygon(0 0, 100% 0, calc(100% - 1.5px) 100%, 1.5px 100%);
  }
  /* maximize — a chisel-cut open square, 2.2px stroke with corner notches */
  .g-max { width: 10px; height: 10px; }
  .g-max::before {
    inset: 0;
    background: none;
    border: 2.2px solid currentColor;
    clip-path: polygon(0 0, 100% 0, 100% calc(100% - 2px), calc(100% - 2px) 100%, 0 100%, 0 2px, 2px 0);
  }
  /* close — broad chisel x (2.6px strokes with bevel tips) */
  .g-close { width: 12px; height: 12px; }
  .g-close::before, .g-close::after {
    top: 4.7px; left: 0.5px;
    width: 11px; height: 2.6px;
    border-radius: 0;
    clip-path: polygon(0 0, calc(100% - 1px) 0, 100% 100%, 1px 100%);
  }
  .g-close::before { transform: rotate(45deg); }
  .g-close::after  { transform: rotate(-45deg); }

  .win-btn.close:hover {
    background: var(--danger);
    border-color: var(--danger);
    color: #fff;
  }
</style>
