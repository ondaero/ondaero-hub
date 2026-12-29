# Container release operations

## Provision once

1. Confirm control of the Docker Hub namespace `jokertrup` and create the repository
   `jokertrup/ondaero-hub`. Grant the publishing account a scoped write token with read access
   and no delete permission. Save `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN` only in
   [Actions secrets](https://github.com/ondaero/ondaero-hub/settings/secrets/actions).
2. Allow the repository to create the GHCR package or grant it write access to the existing
   package. The promotion job uses the short-lived GitHub token. Only this job gets
   `packages: write` and OIDC. PR jobs need only repository read access.
3. Restrict who may publish releases, change workflows, push to main or create release tags.
   Make CI the sole registry writer. Enable immutable full version and commit tags where the registry
   supports them. Leave rolling aliases mutable. Registry tag updates across services are not atomic.
4. Only after owner approval, enable public visibility in both registries and set the Actions
   variable `PUBLIC_IMAGES=true`. GHCR visibility may require a manual change after the first
   package creation. If the organization restricts public packages, coordinate the visibility
   change with its owner. Retry failed anonymous pull jobs on the original run.

## Triggers and checks

PRs build without publication. Pushes to main and **Run workflow** on main run the same CI and
publish `develop` for the current tip. To release, update Cargo.toml and Cargo.lock together,
merge, tag the approved commit with the package version (optional `v` prefix), then publish
a GitHub Release. Tag pushes alone do nothing. A release with a mismatched version fails.
Every build gets `sha-XXXXXXX`. Releases get the exact version. Only stable versions can
advance the minor, major and `latest` aliases. Older stable series can receive patches without
moving newer aliases backwards. Mark previews as prereleases and use a distinct Cargo version
such as `1.2.0-rc.1`. Do not reuse a preview version for a stable build.

The native jobs use Buildx to export OCI layouts on Linux x86-64 and ARM64. They check the
BuildKit SPDX SBOM and SLSA provenance subjects, scan the Rust lockfile and runtime, and test
both Compose configurations. The final CI job assembles one index and exercises recovery in
a runner-local registry without signing or pushing to either production registry.

Promotion copies the same OCI graph into both registries with ORAS. Cosign keyless signatures
cover the index, including the digests of both platforms and their BuildKit attestation manifests.
The job verifies the signer, workflow commit and issuer, reads back each graph, verifies blob
digests, checks the SBOM and provenance subjects and confirms each selected tag resolves to the
expected index and platform descriptors. Static binaries can yield sparse runtime package lists.
Trivy also generates a CycloneDX inventory from Cargo.lock. CI requires core crates to appear
and promotion signs and verifies this separate attestation for the same index in each registry.
Candidate tags are staging references, never a
deployment channel. Review the workflow summary for digests and compressed layer sizes.

## Verify and recover

Set `REPO` to either image repository, `DIGEST` to the complete index digest from the promotion
summary, `COMMIT` to the full commit SHA and `REF` to the signing workflow ref (usually
`refs/heads/main` for a promoted development build, otherwise the exact `refs/tags/…`).

```sh
cosign verify --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity "https://github.com/ondaero/ondaero-hub/.github/workflows/docker-publish.yml@$REF" \
  --certificate-github-workflow-sha "$COMMIT" "$REPO@$DIGEST"
cosign verify-attestation --type cyclonedx --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity "https://github.com/ondaero/ondaero-hub/.github/workflows/docker-publish.yml@$REF" \
  --certificate-github-workflow-sha "$COMMIT" "$REPO@$DIGEST" > verified-cargo-attestation.jsonl
docker buildx imagetools inspect "$REPO@$DIGEST"
docker buildx imagetools inspect "$REPO@$DIGEST" --format '{{json .Provenance}}'
docker buildx imagetools inspect "$REPO@$DIGEST" --format '{{json .SBOM}}'
```

Docker Hub may list a new signature a few seconds after accepting it. Promotion waits up to two
minutes per registry for a signature or attestation that is not listed yet. A wrong signature,
a network error or any other failure stops it at once. Tags, outputs and the summary are written
only after both registries pass, so a failed check leaves only candidate tags.

On failure, fix access or registry availability and **re-run failed jobs** on the original run
while the 14-day candidate artifact is available. If a full version or SHA is already present,
the workflow recovers the previously signed index for that exact commit and version. It never
rebuilds over that tag. Conflicting digests, unknown signatures, authentication failures or
short SHA collisions require investigation. Keep the immutable tags intact. If a version
was issued incorrectly, publish a new patch version. For a visibility failure, enable public
access only with approval and retry the pull jobs.
