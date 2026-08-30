%define _binary_payload w9.gzdio
Name:           redmine-nextcloud-sync
Version:        0.2.0
Release:        %mkrel 1
Summary:        One-way Redmine workload synchronization to a Nextcloud calendar

License:        MIT
URL:            https://example.org/redmine-nextcloud-sync
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo-rpm-macros >= 2
BuildRequires:  rust-std >= 1.85
BuildRequires:  rustc >= 1.85
# Build-only crates; not needed at runtime.
BuildRequires:  cargo-crate:wiremock

%description
redmine-nextcloud-sync periodically fetches active Redmine issues (REST API,
read-only) and mirrors them as transparent all-day events in a shared
Nextcloud calendar via CalDAV. Events show WIP load levels and overdue tasks;
Redmine remains the single source of truth and is never modified.

%prep
%setup -q

%build
cargo build --release --locked
# Vendoring note: for offline builds use `cargo vendor` + .cargo/config.toml.

%install
rm -rf %{buildroot}
install -d -m 0755 %{buildroot}%{_bindir}
install -m 0755 target/release/%{name} %{buildroot}%{_bindir}/%{name}

install -d -m 0755 %{buildroot}%{_sysconfdir}/%{name}
install -m 0644 config.example.toml \
    %{buildroot}%{_sysconfdir}/%{name}/config.toml

install -d -m 0755 %{buildroot}%{_sysconfdir}/sysconfig
install -m 0600 packaging/alt/sysconfig.redmine-nextcloud-sync \
    %{buildroot}%{_sysconfdir}/sysconfig/%{name}

install -d -m 0755 %{buildroot}%{_unitdir}
install -m 0644 packaging/alt/%{name}.service %{buildroot}%{_unitdir}/%{name}.service

install -d -m 0755 %{buildroot}%{_sysusersdir}
install -m 0644 packaging/alt/%{name}.sysusers %{buildroot}%{_sysusersdir}/%{name}.sysusers

install -d -m 0755 %{buildroot}%{_tmpfilesdir}
install -m 0644 packaging/alt/%{name}.tmpfiles %{buildroot}%{_tmpfilesdir}/%{name}.tmpfiles

%files
%{_bindir}/%{name}
%config(noreplace) %{_sysconfdir}/%{name}/config.toml
%attr(0600, root, root) %config(noreplace) %{_sysconfdir}/sysconfig/%{name}
%{_unitdir}/%{name}.service
%{_sysusersdir}/%{name}.sysusers
%{_tmpfilesdir}/%{name}.tmpfiles

%changelog
* Sun Aug 30 2026 Artyom Sinyugin <writers@altlinux.org> - 0.2.0-1
- Display-only Redmine statuses (additional_calendar_status_ids): shown in
  the calendar and member summaries, excluded from WIP/overdue.
- Full canonical issue URLs in event summary, description and URL property;
  status name shown in task events.
* Sat Aug 29 2026 Artyom Sinyugin <writers@altlinux.org> - 0.1.0-1
- Initial package: binary, hardened systemd unit, sysusers/tmpfiles and
  example configuration with secrets kept in /etc/sysconfig (0600).
