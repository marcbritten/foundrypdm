Name:           foundrypdm
Version:        %{?pdm_version}%{!?pdm_version:0.1.0}
Release:        1%{?dist}
Summary:        Self-hosted engineering data management server
License:        MIT
URL:            https://github.com/ocpistol-bec/foundrypdm

BuildRequires:  systemd-rpm-macros
Requires:       bash, ca-certificates, coreutils, findutils, postgresql-server, shadow-utils, tar
Recommends:     dbus, systemd

# Binaries and portal assets are staged by packaging/linux/build-rpm.sh.
%define __strip /bin/true
%define debug_package %{nil}

%description
FoundryPDM stores versioned CAD files, check-in/out leases, BOM metadata,
and manufacturing outputs with a web portal and REST API backed by
PostgreSQL.

%install
mkdir -p \
    %{buildroot}%{_bindir} \
    %{buildroot}%{_sbindir} \
    %{buildroot}%{_datadir}/foundrypdm/portal \
    %{buildroot}%{_unitdir}

install -m 755 %{_sourcedir}/pdm-server %{buildroot}%{_bindir}/pdm-server
install -m 755 %{_sourcedir}/pdm-cli %{buildroot}%{_bindir}/pdm-cli
for opt in sparrow solidcraft-cli; do
    if [ -x "%{_sourcedir}/$opt" ]; then
        install -m 755 "%{_sourcedir}/$opt" "%{buildroot}%{_bindir}/$opt"
    fi
done

cp -a %{_sourcedir}/portal/. %{buildroot}%{_datadir}/foundrypdm/portal/
install -m 755 %{_sourcedir}/foundrypdm-env-init %{buildroot}%{_datadir}/foundrypdm/foundrypdm-env-init
install -m 755 %{_sourcedir}/backup.sh %{buildroot}%{_datadir}/foundrypdm/backup.sh
install -m 755 %{_sourcedir}/restore.sh %{buildroot}%{_datadir}/foundrypdm/restore.sh
install -m 644 %{_sourcedir}/pdm.env.example %{buildroot}%{_datadir}/foundrypdm/pdm.env.example
install -m 644 %{_sourcedir}/foundrypdm.env.example %{buildroot}%{_datadir}/foundrypdm/foundrypdm.env.example
install -m 755 %{_sourcedir}/foundrypdm-cli %{buildroot}%{_sbindir}/foundrypdm-cli

install -m 644 %{_sourcedir}/foundrypdm-server.service %{buildroot}%{_unitdir}/foundrypdm-server.service
install -m 644 %{_sourcedir}/foundrypdm-backup.service %{buildroot}%{_unitdir}/foundrypdm-backup.service
install -m 644 %{_sourcedir}/foundrypdm-backup.timer %{buildroot}%{_unitdir}/foundrypdm-backup.timer

%pre
if ! getent group pdm >/dev/null; then
    groupadd --system pdm
fi
if ! getent passwd pdm >/dev/null; then
    useradd --system --gid pdm --home-dir /var/lib/pdm --no-create-home --shell /sbin/nologin pdm
fi

%post
set -e
%{_datadir}/foundrypdm/foundrypdm-env-init

if [ -d /run/systemd/system ]; then
    if [ ! -f /var/lib/pgsql/data/PG_VERSION ] && command -v postgresql-setup >/dev/null 2>&1; then
        postgresql-setup --initdb || true
    fi
    systemctl enable --quiet --now postgresql
    pw=$(sed -n 's/^PDM_DB_PASSWORD=//p' /etc/foundrypdm/foundrypdm.env | tail -n 1)
    for _ in $(seq 1 60); do
        runuser -u postgres -- pg_isready -q && break
        sleep 1
    done
    # Fedora and RHEL set up PostgreSQL with `ident` for local network connections, and `ident`
    # refuses the password in server.env. Let the pdm role use its password for its own database.
    # The first rule that matches decides, so the rule goes at the top. No other rule changes.
    hba=$(runuser -u postgres -- psql -X -tAc 'SHOW hba_file')
    rule='host    pdm    pdm    127.0.0.1/32    scram-sha-256'
    if ! grep -qxF "$rule" "$hba"; then
        cp -p "$hba" "$hba.before-foundrypdm"
        { echo '# FoundryPDM: the pdm role signs in with its password.'; echo "$rule"; cat "$hba.before-foundrypdm"; } > "$hba"
        runuser -u postgres -- psql -X -q -d postgres -c 'SELECT pg_reload_conf()' >/dev/null
    fi
    runuser -u postgres -- psql -X -q -v ON_ERROR_STOP=1 -d postgres <<SQL
SET password_encryption = 'scram-sha-256';
DO \$\$ BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'pdm') THEN CREATE ROLE pdm LOGIN; END IF;
END \$\$;
ALTER ROLE pdm WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD '$pw';
SQL
    if [ "$(runuser -u postgres -- psql -X -tAc "SELECT 1 FROM pg_database WHERE datname = 'pdm'")" != 1 ]; then
        runuser -u postgres -- createdb --owner pdm --encoding UTF8 --template template0 pdm
    fi
    systemctl daemon-reload
    systemctl enable --quiet foundrypdm-server.service foundrypdm-backup.timer
    systemctl restart foundrypdm-server.service
    systemctl start foundrypdm-backup.timer
fi

%preun
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
    systemctl stop foundrypdm-backup.timer foundrypdm-server.service >/dev/null 2>&1 || true
    systemctl disable foundrypdm-backup.timer foundrypdm-server.service >/dev/null 2>&1 || true
fi

%postun
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
if [ "$1" -eq 0 ]; then
    echo "foundrypdm: removed program files. Config (/etc/foundrypdm), vault blobs (/var/lib/pdm/blobs), backups (/var/backups/foundrypdm), and database 'pdm' were preserved."
fi

%files
%{_bindir}/pdm-server
%{_bindir}/pdm-cli
%{_sbindir}/foundrypdm-cli
%{_datadir}/foundrypdm
%{_unitdir}/foundrypdm-server.service
%{_unitdir}/foundrypdm-backup.service
%{_unitdir}/foundrypdm-backup.timer
%if 0%{?with_sparrow}
%{_bindir}/sparrow
%endif
%if 0%{?with_solidcraft_cli}
%{_bindir}/solidcraft-cli
%endif
