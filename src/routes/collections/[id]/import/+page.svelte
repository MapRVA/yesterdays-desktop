<script lang="ts">
    import { page } from "$app/state";
    import { goto } from "$app/navigation";
    import { auth } from "$lib/auth.svelte";
    import { invoke } from "@tauri-apps/api/core";
    import { listen, type UnlistenFn } from "@tauri-apps/api/event";
    import { open as openDialog } from "@tauri-apps/plugin-dialog";

    type Collection = {
        id: number;
        name: string;
        image_count: number;
        source: { id: number; name: string };
    };

    type PreCollection = {
        id: number;
        name: string;
        review_url: string;
        counts: {
            uploading: number;
            awaiting_review: number;
            reserved: number;
            queued_for_import: number;
            errors: number;
        };
    };

    type Sidecar = {
        filename: string;
        title: string;
        original_date: string;
        edtf_date: string;
        source_url: string | null;
        description: string | null;
        creator: string | null;
        reference_id: string | null;
        license_name: string | null;
        rotation: number;
        mirror: string;
        subjects: string[];
    };

    type PreflightPair = {
        stem: string;
        sidecar_path: string;
        image_path: string;
        sidecar: Sidecar;
    };

    type CompletedPair = {
        stem: string;
        done_path: string;
        image_id: number | null;
        staged: boolean;
        skipped: boolean;
    };

    type PreflightError = { source: string; message: string };

    type PreflightResult = {
        folder: string;
        pending: PreflightPair[];
        completed: CompletedPair[];
        errors: PreflightError[];
        license_names: string[];
    };

    type ImportStatus = "pending" | "committed" | "skipped" | "failed";

    type ImportItem = {
        stem: string;
        sidecar_path: string;
        image_path: string;
        status: ImportStatus;
        error?: string;
        image_id?: number;
        pre_image_uuid?: string;
        uploaded?: boolean;
    };

    type ImportsStateResponse = {
        items: ImportItem[];
        active: boolean;
        paused: boolean;
        folder: string | null;
        pre_collection_id: number | null;
        concurrency: number;
        warnings: string[];
    };

    type ImportProgress = {
        stem: string;
        status: ImportStatus;
        error?: string;
        image_id?: number;
        pre_image_uuid?: string;
        done: number;
        total: number;
    };

    type ImportActivity = {
        stem: string;
        phase: "uploading" | "committing" | "retrying";
        error?: string;
        retry?: number;
        max_retries?: number;
        retry_in_secs?: number;
    };

    type ImportComplete = { paused: boolean; stopped_on_error: boolean };
    type ImportErrorEvent = { message: string };

    const CONCURRENCY_KEY = "importConcurrency";
    const CONCURRENCY_CHOICES = [1, 2, 3, 4, 5, 6, 7, 8];

    let collectionId = $derived(page.params.id!);
    let collection: Collection | null = $state(null);
    // The collection's review queue, if it has one: new images are staged
    // there instead of being imported directly.
    let preCollection = $state<PreCollection | null>(null);
    let loading = $state(true);
    let loadError = $state("");

    let folder = $state<string | null>(null);
    let preflight = $state<PreflightResult | null>(null);
    let preflightRunning = $state(false);
    let preflightError = $state("");

    let concurrency = $state(
        Number(localStorage.getItem(CONCURRENCY_KEY)) || 4,
    );
    $effect(() => {
        localStorage.setItem(CONCURRENCY_KEY, String(concurrency));
    });

    let batchItems: ImportItem[] = $state([]);
    let batchActive = $state(false);
    let batchPaused = $state(false);
    let batchPreCollectionId = $state<number | null>(null);
    let batchWarnings: string[] = $state([]);
    // What each running image is doing right now, by stem.
    let activities: Record<string, ImportActivity> = $state({});
    let batchError = $state("");
    let starting = $state(false);
    let pausing = $state(false);
    let clearing = $state(false);
    // Clearing a staged batch cancels its open slots on the server; if that
    // fails, offer to clear locally anyway.
    let clearFailed = $state(false);

    let batchStaged = $derived(
        batchItems.length > 0
            ? batchPreCollectionId !== null
            : preCollection !== null,
    );
    // A direct batch saved before the collection started requiring review
    // can't finish: its commits will be refused.
    let batchNeedsRestaging = $derived(
        batchItems.length > 0 &&
            batchPreCollectionId === null &&
            preCollection !== null,
    );
    let committedCount = $derived(
        batchItems.filter((i) => i.status === "committed").length,
    );
    let skippedCount = $derived(
        batchItems.filter((i) => i.status === "skipped").length,
    );
    let failedCount = $derived(
        batchItems.filter((i) => i.status === "failed").length,
    );
    let pendingCount = $derived(
        batchItems.filter((i) => i.status === "pending").length,
    );
    let totalCount = $derived(batchItems.length);
    let pct = $derived(
        totalCount > 0
            ? Math.round(
                  ((committedCount + skippedCount + failedCount) /
                      totalCount) *
                      100,
              )
            : 0,
    );
    let canResume = $derived(
        !batchActive && (pendingCount > 0 || failedCount > 0),
    );
    let failures = $derived(batchItems.filter((i) => i.status === "failed"));
    let activityList = $derived(
        Object.values(activities).sort((a, b) => a.stem.localeCompare(b.stem)),
    );
    // Last finished item in stem order: where a stopped batch left off.
    let lastDone = $derived(
        batchItems.reduce<ImportItem | null>(
            (last, i) =>
                i.status === "committed" && (!last || i.stem > last.stem)
                    ? i
                    : last,
            null,
        ),
    );
    let reviewUrl = $derived(preCollection?.review_url ?? null);

    function authHeaders(): HeadersInit {
        return auth.accessToken
            ? { Authorization: `Bearer ${auth.accessToken}` }
            : {};
    }

    $effect(() => {
        if (!auth.hydrated) return;
        if (!auth.user) {
            goto("/", { replaceState: true });
            return;
        }
        const id = collectionId;
        void loadCollection(id);
    });

    async function loadCollection(id: string) {
        loading = true;
        loadError = "";
        collection = null;
        preCollection = null;
        try {
            const resp = await fetch(
                `${auth.instanceUrl}/api/v2/collections/${id}/`,
                { headers: authHeaders() },
            );
            if (!resp.ok)
                throw new Error(`Collection: server returned ${resp.status}`);
            collection = await resp.json();
            await Promise.all([loadPreCollection(id), refreshBatchState()]);
        } catch (e) {
            loadError = String(e);
        } finally {
            loading = false;
        }
    }

    async function loadPreCollection(id: string) {
        const resp = await fetch(
            `${auth.instanceUrl}/api/v2/pre-collections/?target_collection=${id}`,
            { headers: authHeaders() },
        );
        // Only importers can see review queues; anyone else can't import here.
        if (resp.status === 403) return;
        if (!resp.ok)
            throw new Error(`Review queue: server returned ${resp.status}`);
        const data: { results: PreCollection[] } = await resp.json();
        preCollection = data.results[0] ?? null;
    }

    async function refreshBatchState() {
        if (!collection) return;
        try {
            const resp = await invoke<ImportsStateResponse>(
                "get_imports_state",
                { collectionId: collection.id },
            );
            batchItems = resp.items;
            batchActive = resp.active;
            batchPaused = resp.paused;
            batchPreCollectionId = resp.pre_collection_id;
            batchWarnings = resp.warnings;
            if (resp.items.length > 0) concurrency = resp.concurrency;
            if (!folder && resp.folder) {
                folder = resp.folder;
            }
        } catch (e) {
            console.error("imports state:", e);
        }
    }

    $effect(() => {
        if (!collection) return;
        const cid = collection.id;
        let cancelled = false;
        const listeners: UnlistenFn[] = [];

        (async () => {
            const register = async (fn: Promise<UnlistenFn>) => {
                const un = await fn;
                if (cancelled) un();
                else listeners.push(un);
            };
            await register(
                listen<ImportProgress>("import-progress", (ev) => {
                    const { stem, status, error, image_id, pre_image_uuid } =
                        ev.payload;
                    batchItems = batchItems.map((i) =>
                        i.stem === stem
                            ? { ...i, status, error, image_id, pre_image_uuid }
                            : i,
                    );
                    const { [stem]: _, ...rest } = activities;
                    activities = rest;
                }),
            );
            await register(
                listen<ImportActivity>("import-activity", (ev) => {
                    activities = {
                        ...activities,
                        [ev.payload.stem]: ev.payload,
                    };
                }),
            );
            await register(
                listen<ImportComplete>("import-complete", () => {
                    activities = {};
                    void refreshBatchState();
                    if (collection)
                        void loadPreCollection(String(collection.id)).catch(
                            () => {},
                        );
                }),
            );
            await register(
                listen<ImportErrorEvent>("import-error", (ev) => {
                    batchError = ev.payload.message;
                }),
            );
            if (!cancelled) void refreshBatchState();
        })();

        return () => {
            cancelled = true;
            listeners.forEach((un) => un());
            if (collection?.id !== cid) {
                batchItems = [];
                activities = {};
            }
        };
    });

    async function pickFolder() {
        const selected = await openDialog({
            directory: true,
            multiple: false,
            title: "Choose folder of paired JSON+image files",
        });
        if (typeof selected === "string" && selected !== folder) {
            folder = selected;
            preflight = null;
            preflightError = "";
            await runPreflight();
        }
    }

    async function runPreflight() {
        if (!folder) return;
        preflightRunning = true;
        preflightError = "";
        preflight = null;
        try {
            preflight = await invoke<PreflightResult>("preflight_imports", {
                folder,
                instanceUrl: auth.instanceUrl,
                accessToken: auth.accessToken ?? "",
            });
        } catch (e) {
            preflightError = String(e);
        } finally {
            preflightRunning = false;
        }
    }

    function signedIn(): boolean {
        if (!auth.accessToken || !auth.refreshToken || !auth.instanceUrl) {
            batchError = "Not signed in.";
            return false;
        }
        return true;
    }

    async function startBatch() {
        if (!collection || !preflight || !folder) return;
        if (preflight.errors.length > 0) return;
        if (preflight.pending.length === 0) return;
        if (!signedIn()) return;

        starting = true;
        batchError = "";
        try {
            // Check again right before starting: whether the collection
            // requires review decides how the batch runs.
            await loadPreCollection(String(collection.id));
            await invoke("start_imports", {
                collectionId: collection.id,
                folder,
                instanceUrl: auth.instanceUrl,
                accessToken: auth.accessToken,
                refreshToken: auth.refreshToken,
                items: preflight.pending.map((p) => ({
                    stem: p.stem,
                    sidecar_path: p.sidecar_path,
                    image_path: p.image_path,
                })),
                preCollectionId: preCollection?.id ?? null,
                concurrency,
            });
            await refreshBatchState();
        } catch (e) {
            batchError = String(e);
        } finally {
            starting = false;
        }
    }

    async function pauseBatch() {
        pausing = true;
        try {
            await invoke("pause_imports");
            await refreshBatchState();
        } catch (e) {
            batchError = String(e);
        } finally {
            pausing = false;
        }
    }

    async function resumeBatch() {
        if (!collection) return;
        if (!signedIn()) return;
        batchError = "";
        try {
            await invoke("resume_imports", {
                collectionId: collection.id,
                instanceUrl: auth.instanceUrl,
                accessToken: auth.accessToken,
                refreshToken: auth.refreshToken,
                concurrency,
            });
            await refreshBatchState();
        } catch (e) {
            batchError = String(e);
        }
    }

    async function clearBatch(force = false) {
        if (!collection) return;
        clearing = true;
        batchError = "";
        try {
            await invoke("clear_imports", {
                collectionId: collection.id,
                instanceUrl: auth.instanceUrl ?? "",
                accessToken: auth.accessToken ?? "",
                refreshToken: auth.refreshToken ?? "",
                force,
            });
            clearFailed = false;
            await refreshBatchState();
            // Re-running preflight gives us a fresh view of the folder
            // (e.g. after a successful batch finished, any .done files
            // get reflected as completed pairs).
            if (folder) await runPreflight();
        } catch (e) {
            batchError = String(e);
            clearFailed = !force && batchStaged;
        } finally {
            clearing = false;
        }
    }
</script>

<nav aria-label="breadcrumb">
    <ol class="breadcrumb">
        <li class="breadcrumb-item"><a href="/browse">Sources</a></li>
        {#if collection}
            <li class="breadcrumb-item">
                <a href="/browse/{collection.source.id}"
                    >{collection.source.name}</a
                >
            </li>
            <li class="breadcrumb-item">
                <a href="/collections/{collection.id}">{collection.name}</a>
            </li>
        {/if}
        <li class="breadcrumb-item active" aria-current="page">
            Import images
        </li>
    </ol>
</nav>

{#if loading}
    <div class="d-flex align-items-center text-body-secondary">
        <span
            class="spinner-border spinner-border-sm me-2"
            role="status"
            aria-hidden="true"
        ></span>
        Loading…
    </div>
{:else if loadError}
    <div class="alert alert-danger" role="alert">{loadError}</div>
{:else if collection}
    <h1 class="mb-3">Import images</h1>
    <p class="text-body-secondary mb-3">
        Import a folder of new images into <strong>{collection.name}</strong>.
        Each image must be paired with a JSON sidecar (e.g.
        <code>000001.json</code> + <code>000001.tif</code>) and the numbering must be contiguous.
    </p>

    {#if batchStaged}
        <div class="alert alert-info small mb-4" role="note">
            <strong>New images are reviewed first.</strong>
            They're staged in the review queue
            {#if preCollection}<strong>{preCollection.name}</strong>{/if}, and
            appear in the collection, in folder order, once staff keep them on
            the website.
            {#if reviewUrl}
                <a href={reviewUrl} target="_blank" rel="noopener noreferrer"
                    >Open the review page</a
                >.
            {/if}
        </div>
    {:else}
        <div class="alert alert-secondary small mb-4" role="note">
            Images are added to the collection directly, in folder order.
        </div>
    {/if}

    <!-- Step 1: pick folder + run preflight -->
    <div class="card mb-4">
        <div class="card-body">
            <h2 class="h5 card-title">1. Choose folder</h2>
            <p class="card-text text-body-secondary small mb-3">
                The folder must contain paired sidecar + image files
                named with zero-padded six-digit stems.
            </p>

            <button
                type="button"
                class="btn btn-outline-primary"
                disabled={preflightRunning || batchActive}
                onclick={pickFolder}
            >
                {folder ? "Change folder…" : "Choose folder…"}
            </button>

            {#if folder}
                <div class="small text-body-secondary text-break mt-3 mb-2">
                    <code>{folder}</code>
                </div>
                <button
                    type="button"
                    class="btn btn-link btn-sm p-0"
                    disabled={preflightRunning || batchActive}
                    onclick={runPreflight}
                >
                    {preflightRunning ? "Re-running…" : "Re-run preflight"}
                </button>
            {/if}

            {#if preflightError}
                <div class="alert alert-danger small mt-3 mb-0" role="alert">
                    {preflightError}
                </div>
            {/if}
        </div>
    </div>

    <!-- Step 2: preflight results -->
    {#if preflight}
        <div class="card mb-4">
            <div class="card-body">
                <h2 class="h5 card-title">2. Preflight</h2>
                {#if preflight.errors.length > 0}
                    <div class="alert alert-danger small mb-3" role="alert">
                        <strong
                            >{preflight.errors.length} blocking issue{preflight
                                .errors.length === 1
                                ? ""
                                : "s"}</strong
                        > — fix these before continuing.
                    </div>
                    <div class="table-responsive mb-3">
                        <table class="table table-sm align-middle">
                            <thead>
                                <tr>
                                    <th style="width: 180px;">File</th>
                                    <th>Issue</th>
                                </tr>
                            </thead>
                            <tbody>
                                {#each preflight.errors as err (err.source + err.message)}
                                    <tr>
                                        <td class="text-break"
                                            ><code>{err.source}</code></td
                                        >
                                        <td class="small">{err.message}</td>
                                    </tr>
                                {/each}
                            </tbody>
                        </table>
                    </div>
                {/if}

                <div class="small text-body-secondary mb-3">
                    <strong>{preflight.pending.length.toLocaleString()}</strong>
                    ready ·
                    <strong
                        >{preflight.completed.length.toLocaleString()}</strong
                    >
                    already done (<code>.json.done</code>)
                </div>

                {#if preflight.pending.length > 0 && preflight.errors.length === 0 && batchItems.length === 0}
                    <div class="d-flex align-items-center gap-3 flex-wrap">
                        <button
                            type="button"
                            class="btn btn-primary"
                            disabled={starting}
                            onclick={startBatch}
                        >
                            {starting
                                ? "Starting…"
                                : `${batchStaged ? "Stage" : "Import"} ${preflight.pending.length.toLocaleString()} image${preflight.pending.length === 1 ? "" : "s"}`}
                        </button>
                        <label class="small text-body-secondary d-flex align-items-center gap-2 mb-0">
                            Parallel uploads
                            <select
                                class="form-select form-select-sm w-auto"
                                bind:value={concurrency}
                            >
                                {#each CONCURRENCY_CHOICES as n (n)}
                                    <option value={n}>{n}</option>
                                {/each}
                            </select>
                        </label>
                    </div>
                {/if}
            </div>
        </div>
    {/if}

    <!-- Step 3: in-progress / finished batch -->
    {#if batchItems.length > 0}
        <div class="card">
            <div class="card-body">
                <h2 class="h5 card-title">3. Upload</h2>
                <div class="small text-body-secondary mb-1">
                    {#if batchActive && batchPaused}
                        Pausing (letting running uploads finish)…
                    {:else if batchActive}
                        {batchStaged ? "Staging" : "Importing"} ({concurrency} at
                        a time)…
                    {:else if pendingCount > 0 || failedCount > 0}
                        Stopped
                    {:else}
                        Finished
                    {/if}
                </div>
                <div class="progress mb-2" role="progressbar">
                    <div
                        class="progress-bar"
                        class:progress-bar-striped={batchActive}
                        class:progress-bar-animated={batchActive &&
                            !batchPaused}
                        style="width: {pct}%"
                    >
                        {pct}%
                    </div>
                </div>
                <div class="small text-body-secondary mb-1">
                    <strong>{committedCount.toLocaleString()}</strong>
                    {batchStaged ? "staged for review" : "imported"}
                    {#if skippedCount > 0}
                        · <strong>{skippedCount.toLocaleString()}</strong> skipped
                        (discarded before)
                    {/if}
                    · <strong>{failedCount.toLocaleString()}</strong> failed ·
                    <strong>{pendingCount.toLocaleString()}</strong> pending ·
                    {totalCount.toLocaleString()} total
                </div>
                {#if lastDone && !batchStaged}
                    <div class="small text-body-secondary mb-3">
                        Last imported: <code>{lastDone.stem}</code>{#if lastDone.image_id != null}
                            {" "}as image #{lastDone.image_id}{/if}.
                    </div>
                {/if}

                {#if activityList.length > 0}
                    <ul class="list-unstyled small mb-3">
                        {#each activityList as a (a.stem)}
                            <li>
                                {#if a.phase === "retrying"}
                                    <span class="text-warning-emphasis">
                                        <strong>Retrying <code>{a.stem}</code></strong>
                                        in {a.retry_in_secs}s (retry {a.retry} of
                                        {a.max_retries})</span
                                    >
                                    {#if a.error}
                                        <div class="text-break text-body-secondary ms-3">
                                            {a.error}
                                        </div>
                                    {/if}
                                {:else}
                                    <span class="text-body-secondary"
                                        >{a.phase === "committing"
                                            ? "Committing"
                                            : "Uploading"}
                                        <code>{a.stem}</code></span
                                    >
                                {/if}
                            </li>
                        {/each}
                    </ul>
                {/if}

                {#if batchNeedsRestaging && !batchActive}
                    <div class="alert alert-warning small" role="alert">
                        This collection now requires review, so the rest of
                        this batch can't be imported directly.
                        <strong>Clear batch</strong>, then import the folder
                        again to stage the remaining images. Images already
                        imported keep their <code>.json.done</code> markers.
                    </div>
                {/if}

                {#each failures as failure (failure.stem)}
                    <div class="alert alert-danger small" role="alert">
                        <strong>{batchStaged ? "Staging" : "Import"} stopped on
                            <code>{failure.stem}</code>.</strong>
                        {failure.error ?? "(no error message)"}
                        <div class="mt-2">
                            Fix the issue (edit the JSON, replace the image,
                            etc.) and click <strong>Resume</strong> to pick up
                            where it left off.
                            {#if batchStaged}
                                Images after it keep their places in the review
                                queue, but staff can't import them until this
                                one is fixed or the batch is cleared.
                            {/if}
                        </div>
                    </div>
                {/each}

                {#each batchWarnings as warning (warning)}
                    <div class="alert alert-warning small" role="status">
                        {warning}
                    </div>
                {/each}

                {#if batchError}
                    <div class="alert alert-danger small" role="alert">
                        {batchError}
                    </div>
                {/if}

                {#if batchStaged && !batchActive && pendingCount === 0 && failedCount === 0 && committedCount > 0}
                    <div class="alert alert-success small" role="status">
                        <strong>{committedCount.toLocaleString()}</strong>
                        image{committedCount === 1 ? " is" : "s are"} waiting
                        for review.
                        {#if reviewUrl}
                            <a
                                href={reviewUrl}
                                target="_blank"
                                rel="noopener noreferrer">Open the review page</a
                            >.
                        {/if}
                    </div>
                {/if}

                <div class="d-flex gap-2 mb-3 flex-wrap align-items-center">
                    {#if batchActive && !batchPaused}
                        <button
                            type="button"
                            class="btn btn-outline-secondary btn-sm"
                            disabled={pausing}
                            onclick={pauseBatch}
                        >
                            {pausing ? "Pausing…" : "Pause"}
                        </button>
                    {/if}
                    {#if canResume && !batchNeedsRestaging}
                        <button
                            type="button"
                            class="btn btn-primary btn-sm"
                            onclick={resumeBatch}
                        >
                            Resume
                        </button>
                        <label class="small text-body-secondary d-flex align-items-center gap-2 mb-0">
                            Parallel uploads
                            <select
                                class="form-select form-select-sm w-auto"
                                bind:value={concurrency}
                            >
                                {#each CONCURRENCY_CHOICES as n (n)}
                                    <option value={n}>{n}</option>
                                {/each}
                            </select>
                        </label>
                    {/if}
                    {#if !batchActive}
                        <button
                            type="button"
                            class="btn btn-outline-danger btn-sm"
                            disabled={clearing}
                            onclick={() => clearBatch(false)}
                        >
                            {clearing ? "Clearing…" : "Clear batch"}
                        </button>
                        {#if clearFailed}
                            <button
                                type="button"
                                class="btn btn-link btn-sm text-danger"
                                disabled={clearing}
                                onclick={() => clearBatch(true)}
                            >
                                Clear anyway (open slots expire within 24 hours)
                            </button>
                        {/if}
                    {/if}
                </div>
            </div>
        </div>
    {/if}
{/if}
