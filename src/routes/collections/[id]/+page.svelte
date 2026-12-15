<script lang="ts">
    import { page } from "$app/state";
    import { goto } from "$app/navigation";
    import { auth } from "$lib/auth.svelte";
    import ImageCard, { type ImageCardData } from "$lib/ImageCard.svelte";

    type Collection = {
        id: number;
        name: string;
        slug: string;
        url: string;
        description: string;
        source: { id: number; name: string; slug: string };
        public: boolean;
        image_count: number;
        images_url: string;
    };

    type PreCollection = {
        id: number;
        name: string;
        description: string;
        review_url: string;
        counts: {
            uploading: number;
            awaiting_review: number;
            reserved: number;
            queued_for_import: number;
            errors: number;
        };
    };

    type ImagesPage = {
        count: number;
        next: string | null;
        previous: string | null;
        results: ImageCardData[];
    };

    let collectionId = $derived(page.params.id!);
    let collection: Collection | null = $state(null);
    let images: ImageCardData[] = $state([]);
    let nextUrl: string | null = $state(null);
    let loading = $state(true);
    let loadingMore = $state(false);
    let error = $state("");

    // The collection's review queue: when it has one, new images are
    // reviewed by staff before they're added.
    let preCollection = $state<PreCollection | null>(null);
    let showRequireReview = $state(false);
    let reviewName = $state("");
    let reviewDescription = $state("");
    let creatingReview = $state(false);
    let reviewError = $state("");

    let actionsOpen = $state(false);
    let actionsContainer: HTMLElement | undefined = $state();

    $effect(() => {
        if (!actionsOpen) return;
        const handler = (e: MouseEvent) => {
            if (
                actionsContainer &&
                !actionsContainer.contains(e.target as Node)
            ) {
                actionsOpen = false;
            }
        };
        window.addEventListener("mousedown", handler);
        return () => window.removeEventListener("mousedown", handler);
    });

    $effect(() => {
        if (!auth.hydrated) return;
        if (!auth.user) {
            goto("/", { replaceState: true });
            return;
        }
        const id = collectionId;
        void load(id);
    });

    function authHeaders(): HeadersInit {
        return auth.accessToken
            ? { Authorization: `Bearer ${auth.accessToken}` }
            : {};
    }

    async function load(id: string) {
        loading = true;
        error = "";
        collection = null;
        images = [];
        nextUrl = null;
        try {
            const [colResp, imgResp] = await Promise.all([
                fetch(`${auth.instanceUrl}/api/v2/collections/${id}/`, {
                    headers: authHeaders(),
                }),
                fetch(
                    `${auth.instanceUrl}/api/v2/images/?collection=${id}&page_size=24`,
                    { headers: authHeaders() },
                ),
            ]);
            if (!colResp.ok)
                throw new Error(`Collection: server returned ${colResp.status}`);
            if (!imgResp.ok)
                throw new Error(`Images: server returned ${imgResp.status}`);
            collection = await colResp.json();
            const imgData: ImagesPage = await imgResp.json();
            images = imgData.results;
            nextUrl = imgData.next;
            if (auth.user?.can_import) await loadPreCollection(id);
        } catch (e) {
            error = String(e);
        } finally {
            loading = false;
        }
    }

    async function loadPreCollection(id: string) {
        preCollection = null;
        try {
            const resp = await fetch(
                `${auth.instanceUrl}/api/v2/pre-collections/?target_collection=${id}`,
                { headers: authHeaders() },
            );
            if (!resp.ok) return;
            const data: { results: PreCollection[] } = await resp.json();
            preCollection = data.results[0] ?? null;
        } catch (e) {
            console.error("review queue:", e);
        }
    }

    function openRequireReview() {
        actionsOpen = false;
        reviewName = collection?.name ?? "";
        reviewDescription = "";
        reviewError = "";
        showRequireReview = true;
    }

    async function requireReview() {
        if (!collection) return;
        creatingReview = true;
        reviewError = "";
        try {
            const resp = await fetch(
                `${auth.instanceUrl}/api/v2/pre-collections/`,
                {
                    method: "POST",
                    headers: {
                        ...authHeaders(),
                        "Content-Type": "application/json",
                    },
                    body: JSON.stringify({
                        name: reviewName.trim(),
                        description: reviewDescription.trim(),
                        target_collection: collection.id,
                    }),
                },
            );
            if (!resp.ok) {
                const body = await resp.json().catch(() => null);
                const detail = body
                    ? Object.values(body).flat().join(" ")
                    : `server returned ${resp.status}`;
                throw new Error(detail);
            }
            preCollection = await resp.json();
            showRequireReview = false;
        } catch (e) {
            reviewError = e instanceof Error ? e.message : String(e);
        } finally {
            creatingReview = false;
        }
    }

    async function loadMore() {
        if (!nextUrl || loadingMore) return;
        loadingMore = true;
        try {
            const resp = await fetch(nextUrl, { headers: authHeaders() });
            if (!resp.ok) throw new Error(`Images: server returned ${resp.status}`);
            const data: ImagesPage = await resp.json();
            images = [...images, ...data.results];
            nextUrl = data.next;
        } catch (e) {
            error = String(e);
        } finally {
            loadingMore = false;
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
        {/if}
        <li class="breadcrumb-item active" aria-current="page">
            {collection?.name ?? "…"}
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
{:else if error}
    <div class="alert alert-danger" role="alert">{error}</div>
{:else if collection}
    <div class="mb-4">
        <div class="d-flex justify-content-between align-items-start gap-3">
            <h1 class="mb-2">
                {collection.name}
                {#if !collection.public}
                    <span class="badge text-bg-warning align-middle fs-6"
                        >Private</span
                    >
                {/if}
            </h1>
            <div class="dropdown" bind:this={actionsContainer}>
                <button
                    type="button"
                    class="btn btn-outline-primary dropdown-toggle"
                    aria-expanded={actionsOpen}
                    onclick={() => (actionsOpen = !actionsOpen)}
                >
                    Actions
                </button>
                <ul
                    class="dropdown-menu dropdown-menu-end"
                    class:show={actionsOpen}
                >
                    <li>
                        <a
                            class="dropdown-item"
                            href="/collections/{collection.id}/import"
                        >
                            Import images
                        </a>
                    </li>
                    <li>
                        <a
                            class="dropdown-item"
                            href="/collections/{collection.id}/upload-replacements"
                        >
                            Upload higher-res replacements
                        </a>
                    </li>
                    {#if auth.user?.can_import && !preCollection}
                        <li>
                            <button
                                type="button"
                                class="dropdown-item"
                                onclick={openRequireReview}
                            >
                                Require review for new images…
                            </button>
                        </li>
                    {/if}
                </ul>
            </div>
        </div>
        {#if collection.description}
            <p class="text-body-secondary mb-2">{collection.description}</p>
        {/if}
        {#if collection.url}
            <a
                href={collection.url}
                target="_blank"
                rel="noopener noreferrer"
                class="small"
            >
                {collection.url}
            </a>
        {/if}
    </div>

    {#if showRequireReview}
        <div class="card mb-4">
            <div class="card-body">
                <h2 class="h5 card-title">Require review for new images</h2>
                <p class="small text-body-secondary">
                    New images imported into this collection will wait in a
                    review queue until staff keep or discard them on the
                    website. Kept images are added in the order they were
                    imported. To turn review off later, an admin deletes the
                    empty queue.
                </p>
                <div class="mb-2">
                    <label class="form-label small" for="review-name"
                        >Queue name</label
                    >
                    <input
                        id="review-name"
                        class="form-control form-control-sm"
                        maxlength="200"
                        bind:value={reviewName}
                    />
                </div>
                <div class="mb-3">
                    <label class="form-label small" for="review-description"
                        >Notes for reviewers (optional)</label
                    >
                    <textarea
                        id="review-description"
                        class="form-control form-control-sm"
                        rows="2"
                        bind:value={reviewDescription}
                    ></textarea>
                </div>
                {#if reviewError}
                    <div class="alert alert-danger small" role="alert">
                        {reviewError}
                    </div>
                {/if}
                <div class="d-flex gap-2">
                    <button
                        type="button"
                        class="btn btn-primary btn-sm"
                        disabled={creatingReview || !reviewName.trim()}
                        onclick={requireReview}
                    >
                        {creatingReview ? "Creating…" : "Require review"}
                    </button>
                    <button
                        type="button"
                        class="btn btn-outline-secondary btn-sm"
                        disabled={creatingReview}
                        onclick={() => (showRequireReview = false)}
                    >
                        Cancel
                    </button>
                </div>
            </div>
        </div>
    {/if}

    {#if preCollection}
        <div class="card mb-4">
            <div class="card-body">
                <div
                    class="d-flex justify-content-between align-items-start gap-3"
                >
                    <div>
                        <h2 class="h5 card-title mb-1">
                            Review queue: {preCollection.name}
                        </h2>
                        <p class="small text-body-secondary mb-2">
                            New images imported here wait for staff review
                            before they're added.
                        </p>
                    </div>
                    <a
                        class="btn btn-outline-primary btn-sm text-nowrap"
                        href={preCollection.review_url}
                        target="_blank"
                        rel="noopener noreferrer">Open review page</a
                    >
                </div>
                <div class="small text-body-secondary">
                    <strong>{preCollection.counts.awaiting_review.toLocaleString()}</strong>
                    awaiting review ·
                    <strong>{preCollection.counts.reserved.toLocaleString()}</strong>
                    being reviewed ·
                    <strong
                        >{preCollection.counts.queued_for_import.toLocaleString()}</strong
                    >
                    kept, waiting to be added
                    {#if preCollection.counts.uploading > 0}
                        ·
                        <strong
                            >{preCollection.counts.uploading.toLocaleString()}</strong
                        > still uploading
                    {/if}
                    {#if preCollection.counts.errors > 0}
                        ·
                        <span class="text-danger"
                            ><strong
                                >{preCollection.counts.errors.toLocaleString()}</strong
                            > failed to import</span
                        >
                    {/if}
                </div>
            </div>
        </div>
    {/if}

    <div class="d-flex justify-content-between align-items-center mb-3">
        <h2 class="mb-0 h4">
            Images
            <span class="text-body-secondary fs-6 fw-normal">
                ({collection.image_count.toLocaleString()})
            </span>
        </h2>
    </div>

    {#if images.length === 0}
        <p class="text-body-secondary">No images in this collection.</p>
    {:else}
        <div class="row">
            {#each images as img (img.id)}
                <ImageCard
                    image={img}
                    href="/collections/{collectionId}/images/{img.id}"
                />
            {/each}
        </div>

        {#if nextUrl}
            <div class="d-flex justify-content-center mb-4">
                <button
                    type="button"
                    class="btn btn-outline-primary"
                    disabled={loadingMore}
                    onclick={loadMore}
                >
                    {#if loadingMore}
                        <span
                            class="spinner-border spinner-border-sm me-2"
                            role="status"
                            aria-hidden="true"
                        ></span>
                        Loading…
                    {:else}
                        Load more
                    {/if}
                </button>
            </div>
        {/if}
    {/if}
{/if}

<style>
    .dropdown-menu.show {
        right: 0;
        left: auto;
    }
</style>
