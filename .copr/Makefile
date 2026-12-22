spec ?= packaging/fedora/deadbeef-ng.spec
outdir ?= .

.PHONY: srpm
srpm:
	@set -eu; \
	missing=""; \
	for tool in git cargo tar xz rpmbuild rpmspec; do \
		command -v "$$tool" >/dev/null 2>&1 || missing="$$missing $$tool"; \
	done; \
	if [ -n "$$missing" ]; then \
		dnf -y install --setopt=install_weak_deps=False git cargo rust tar xz rpm-build; \
	fi; \
	version="$$(rpmspec -q --qf '%{version}\n' "$(spec)" | head -n1)"; \
	outdir_abs="$$(mkdir -p "$(outdir)" && cd "$(outdir)" && pwd)"; \
	stage="$$(mktemp -d)"; \
	trap 'rm -rf "$$stage"' EXIT; \
	mkdir -p "$$stage/SOURCES" "$$stage/vendor-stage"; \
	git -c safe.directory="$$PWD" archive --format=tar.gz --prefix="deadbeef-ng-$${version}/" \
		-o "$$stage/SOURCES/deadbeef-ng-$${version}.tar.gz" HEAD; \
	if [ -n "$${CARGO_OFFLINE:-}" ]; then \
		cargo vendor --offline --locked --versioned-dirs "$$stage/vendor-stage/vendor" \
			> "$$stage/vendor-stage/vendor-config.toml"; \
	else \
		cargo fetch --locked; \
		cargo vendor --offline --locked --versioned-dirs "$$stage/vendor-stage/vendor" \
			> "$$stage/vendor-stage/vendor-config.toml"; \
	fi; \
	tar -C "$$stage/vendor-stage" -cJf "$$stage/SOURCES/deadbeef-ng-$${version}-vendor.tar.xz" vendor; \
	rpmbuild -bs --define "_topdir $$stage" --define "_srcrpmdir $$outdir_abs" --define "dist %{nil}" "$(spec)"
