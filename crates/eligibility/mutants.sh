#!/usr/bin/env bash
set -euo pipefail

crate="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}"

copy="$work/crate"
mkdir -p "$copy"
cp -R "$crate/Cargo.toml" "$crate/Cargo.lock" "$crate/src" "$crate/tests" "$copy/"
cd "$copy"

names=()
files=()
olds=()
news=()
mutant() {
	names+=("$1")
	files+=("$2")
	olds+=("$3")
	news+=("$4")
}

mutant "refuted evidence counts as verified" src/evidence.rs \
	'Some(Evidence::Refuted) => Err(Gap::Refuted),' \
	'Some(Evidence::Refuted) => Ok(Basis::Measured),'
mutant "missing evidence counts as verified" src/evidence.rs \
	'None => Err(Gap::Missing),' \
	'None => Ok(Basis::Measured),'
mutant "group loss ignored" src/supply.rs \
	'if Some(upstream) != lost {' \
	'if true {'
mutant "only the totals are checked" src/failover.rs \
	'if step == needs {' \
	'if true {'
mutant "customers share the room in a pool" src/failover.rs \
	'self.room[loss][pool][r] -= customer[r];' \
	'self.room[loss][pool][r] -= 0;'
mutant "the backup may be behind the lost upstream" src/failover.rs \
	'.filter(|p| pools[p.home].upstream != pools[p.backup].upstream)' \
	'.filter(|p| p.home != p.backup)'
mutant "the reserve needs no room beside the customers" src/failover.rs \
	'match plan.lacks_reserve() {' \
	'match None::<usize> {'
mutant "each model gives the customers new limits" src/failover.rs \
	'.all(|&(_, other)| self.pool_after(loss, other) != pool)' \
	'.all(|_| true)'
mutant "a later model takes no room" src/failover.rs \
	'.all(|&(_, other)| self.pool_after(loss, other) != pool)' \
	'.all(|_| false)'
mutant "the search never tries another pool" src/failover.rs \
	'const EXTRA_STEPS: usize = 1_000;' \
	'const EXTRA_STEPS: usize = 1;'
mutant "burst headroom takes the reserve" src/failover.rs \
	'.saturating_sub(must_keep[loss][pool][r]);' \
	';'
mutant "a reserve short by less than a 64-bit part passes" src/failover.rs \
	'for _ in 0..count + 2 {' \
	'for _ in 0..2 {'
mutant "a reserve that fits exactly is short" src/failover.rs \
	$'    }\n    true\n}' \
	$'    }\n    false\n}'
mutant "burst headroom leaves the rest of the reserve a unit short" src/failover.rs \
	'.filter(carried).count()' \
	'.count()'
mutant "burst headroom leaves a unit too many" src/failover.rs \
	'.filter(carried).count()' \
	'.filter(|_| false).count()'
mutant "burst headroom has no backup" src/failover.rs \
	'after.reduce(|a, b| a.least(&b))' \
	'after.reduce(|a, _| a)'
mutant "burst headroom without room for a call" src/failover.rs \
	'if scarcest(&burst) == Some(0) {' \
	'if false {'
mutant "shared quota counted per route" src/supply.rs \
	'eligible.push((upstream, pool));' \
	'for _ in 0..eligible_routes { eligible.push((upstream, pool)); }'
mutant "reserve removed" src/lib.rs \
	'pub const RESERVE_BP: u64 = 2_000;' \
	'pub const RESERVE_BP: u64 = 0;'
mutant "pending settlement counted as cash" src/cash.rs \
	'.checked_sub(position.available)' \
	'.checked_sub(position.available.checked_add(position.pending_settlement).ok_or(Overflow)?)'
mutant "expansion tiers need only the initial checks" src/launch.rs \
	'Phase::Expansion => &LaunchCheck::ALL,' \
	'Phase::Expansion => &LaunchCheck::INITIAL,'
mutant "price shock removed" src/lib.rs \
	'pub const PRICE_SHOCK_BP: u64 = 1_000;' \
	'pub const PRICE_SHOCK_BP: u64 = 0;'
mutant "non-live-grade basis can authorize" src/evidence.rs \
	'matches!(self, Basis::SupplierWritten | Basis::Measured)' \
	'true'
mutant "overflow saturates instead of holding" src/money.rs \
	'Usd::from_pico(self.0.checked_mul(factor)?).ok()' \
	'Some(Usd(self.0.saturating_mul(factor).min(Usd::MAX.0)))'
mutant "seat cap at next tier removed" src/tier.rs \
	'pooled.min(next.single_seat()[r])' \
	'pooled'
mutant "cost screen admits one basis point over" src/supply.rs \
	'Some(cost_bp) if cost_bp > MAX_COST_SHARE_BP =>' \
	'Some(cost_bp) if cost_bp > MAX_COST_SHARE_BP + 1 =>'
mutant "pool with unknown capacity counted" src/supply.rs \
	'Some(upstream) if capacity_known && eligible_routes > 0 && !refuted =>' \
	'Some(upstream) if eligible_routes > 0 && !refuted =>'
mutant "any text parses as an id" src/lib.rs \
	"if text.split('-').all(word) && !PLACEHOLDER_IDS.contains(&text) {" \
	'if true {'
mutant "placeholder words parse as ids" src/lib.rs \
	'&& !PLACEHOLDER_WORDS.contains(&w)' \
	''
mutant "a refuted upstream counts for other services" src/supply.rs \
	'.filter(|_| !contradicted);' \
	'.filter(|_| true);'
mutant "upstream identity needs no evidence" src/supply.rs \
	'for &check in RouteCheck::required(&self.service) {' \
	'for &check in RouteCheck::required(&self.service).iter().filter(|c| **c != RouteCheck::Upstream) {'
mutant "a refuted sibling route leaves its pool counted" src/supply.rs \
	'Some(upstream) if capacity_known && eligible_routes > 0 && !refuted =>' \
	'Some(upstream) if capacity_known && eligible_routes > 0 =>'
mutant "a record for other values counts" src/record.rs \
	'if record.claim != *claim {' \
	'if false {'
mutant "an untrusted source counts" src/record.rs \
	'} else if !self.trusted.contains(&record.source) {' \
	'} else if false {'
mutant "an expired record counts" src/record.rs \
	'} else if !(record.valid_from..record.valid_until).contains(&self.now) {' \
	'} else if !(record.valid_from..=record.valid_until).contains(&self.now) {'
mutant "a refuting record counts as support" src/record.rs \
	'} else if record.verdict == Verdict::Refutes {' \
	'} else if false {'
mutant "a supporting record outweighs records against it" src/record.rs \
	'Some(problem) => Err(problem),
            None if supported => Ok(()),' \
	'_ if supported => Ok(()),
            Some(problem) => Err(problem),'
mutant "a trusted record of other values only withholds" src/record.rs \
	'if record.verdict == Verdict::Supports && self.speaks(record) {' \
	'if false {'
mutant "untrusted or expired records contradict" src/record.rs \
	'if record.verdict == Verdict::Supports && self.speaks(record) {' \
	'if record.verdict == Verdict::Supports {'
mutant "records against a claim only withhold" src/book.rs \
	'if problem.holds() {' \
	'if false {'
mutant "refutations of routes the caller omits ignored" src/book.rs \
	'for claim in registry.refuted_routes(pool, service) {' \
	'for claim in registry.refuted_routes(pool, service).take(0) {'
mutant "an upstream refutation counts only for its service" src/record.rs \
	'if p == pool && (s == service || *check == RouteCheck::Upstream))' \
	'if p == pool && s == service)'
mutant "refutations in uncounted pools hold" src/record.rs \
	'if p == pool && (s == service || *check == RouteCheck::Upstream))' \
	'if (s == service || *check == RouteCheck::Upstream))'
mutant "refutations for unsold services hold" src/record.rs \
	'if p == pool && (s == service || *check == RouteCheck::Upstream))' \
	'if p == pool)'
mutant "route claims name no pool" src/supply.rs \
	'.map(|&check| Claim::Route {
                pool: pool.clone(),' \
	'.map(|&check| Claim::Route {
                pool: PoolId::parse("syn-any-pool").unwrap(),'
mutant "route claims name no service" src/supply.rs \
	'route: self.id.clone(),
                service: self.service.clone(),
                check,' \
	'route: self.id.clone(),
                service: Service::Compute,
                check,'
mutant "pool route list needs no record" src/supply.rs \
	'claims.push(Claim::PoolRoutes {' \
	'drop(Claim::PoolRoutes {'
mutant "a record placing a counted route elsewhere ignored" src/record.rs \
	'.then_some(RecordProblem::Contradicted);' \
	'.then_some(RecordProblem::Contradicted).filter(|_| false);'
mutant "only a supporting record can misplace a route" src/record.rs \
	'.filter(|r| self.speaks(r))' \
	'.filter(|r| self.speaks(r) && r.verdict == Verdict::Supports)'
mutant "untrusted or expired records misplace a route" src/record.rs \
	'.filter(|r| self.speaks(r))' \
	'.filter(|_| true)'
mutant "route lists place no routes" src/record.rs \
	'Claim::PoolRoutes { pool, routes } => routes
                .iter()
                .map(|(route, service)| (route, (pool, service)))
                .collect(),' \
	'Claim::PoolRoutes { .. } => Vec::new(),'
mutant "a route moved to another service stays placed" src/record.rs \
	'route == ours && at != here' \
	'route == ours && at.0 != here.0'
mutant "a route moved to another pool stays placed" src/record.rs \
	'route == ours && at != here' \
	'route == ours && at.1 != here.1'
mutant "any record naming a counted route misplaces it" src/record.rs \
	'route == ours && at != here' \
	'route == ours'
mutant "a research record authorizes" src/record.rs \
	'} else if !record.basis.is_live_grade() {' \
	'} else if false {'
mutant "a record for another decision counts" src/record.rs \
	'} else if record.decision != *decision {' \
	'} else if false {'
mutant "the decision need not open the tier" src/book.rs \
	'gate.claims.push(Claim::Tier(sale.tier));' \
	''
mutant "cash needs no record" src/book.rs \
	'gate.claims.push(Claim::Cash(snapshot.cash.clone()));' \
	''
mutant "projection needs no record" src/book.rs \
	'.push(Claim::Projection(snapshot.projection.clone()));' \
	'.retain(|_| true);'
mutant "upstream identity needs no record" src/supply.rs \
	'claims.push(Claim::PoolUpstream {' \
	'drop(Claim::PoolUpstream {'
mutant "capacity needs no record" src/supply.rs \
	'claims.push(Claim::PoolCapacity {' \
	'drop(Claim::PoolCapacity {'
mutant "route cost needs no record" src/supply.rs \
	'let cost = self.cost_bp.map(|cost_bp| Claim::RouteCost {' \
	'let cost = None::<u64>.map(|cost_bp| Claim::RouteCost {'
mutant "only the first catalog model stressed" src/book.rs \
	'.map(Service::Model)' \
	'.take(1).map(Service::Model)'
mutant "burst headroom kept while paused" src/book.rs \
	'let burst_headroom = if gate.reasons.is_empty() {' \
	'let burst_headroom = if true {'
mutant "each model assessed on its own" src/book.rs \
	'for services in [models.as_slice(), &[Service::Compute]] {' \
	'for services in models.chunks(1).chain([&[Service::Compute][..]]) {'
mutant "commit records a qualified sale" src/book.rs \
	'if decision != Decision::Authorized {' \
	'if matches!(decision, Decision::Held { .. }) {'
mutant "committed credit forgotten" src/book.rs \
	'.and_then(|credit| credit.checked_add(self.committed_credit).ok_or(Overflow))
                .and_then(|credit| cash::shortfall(&snapshot.cash, credit))' \
	'.and_then(|credit| cash::shortfall(&snapshot.cash, credit))'
mutant "supplier balances pay bills and refunds" src/cash.rs \
	'.checked_sub(position.available)' \
	'.checked_sub(position.available.checked_add(position.eligible_supplier_balances).ok_or(Overflow)?)'
mutant "a decrease accepted as an increase" src/book.rs \
	'new.tier >= old.tier && new.seats >= old.seats && new != old' \
	'new != old'
mutant "cash ignores the new credit" src/cash.rs \
	'.checked_add(added_credit)' \
	'.checked_add(Usd::ZERO)'
mutant "projection checked against the sale alone" src/book.rs \
	'snapshot.projection.uncovered(post_sale.iter().copied())' \
	'snapshot.projection.uncovered([&contract])'
mutant "projection may omit a sold tier" src/projection.rs \
	'(booked > projected).then_some((tier, booked, projected))' \
	'(booked > projected && projected > 0).then_some((tier, booked, projected))'
mutant "zero stressed net passes" src/projection.rs \
	'if self.stressed_net > 0 {' \
	'if self.stressed_net >= 0 {'

replace() {
	python3 - "$1" "$2" "$3" <<'PY'
import pathlib
import sys

path, old, new = sys.argv[1:4]
file = pathlib.Path(path)
text = file.read_text()
count = text.count(old)
if count != 1:
    sys.exit(f"anchor found {count} times in {path}: {old}")
file.write_text(text.replace(old, new))
PY
}

echo "baseline: cargo test --offline --quiet"
if ! cargo test --offline --quiet >"$work/baseline.log" 2>&1; then
	cat "$work/baseline.log"
	echo "baseline fails; mutants prove nothing" >&2
	exit 1
fi

failures=0
printf '%-3s %-48s %-9s %s\n' "#" "mutant" "result" "caught by"
for i in "${!names[@]}"; do
	file="${files[$i]}"
	detail=""
	if ! replace "$file" "${olds[$i]}" "${news[$i]}" 2>"$work/anchor.log"; then
		result="NO-ANCHOR"
		detail="$(tail -n 1 "$work/anchor.log")"
	elif ! cargo test --offline --quiet --no-run >"$work/build.log" 2>&1; then
		result="NO-BUILD"
		detail="$(grep -m 1 '^error' "$work/build.log" || true)"
	elif cargo test --offline --quiet --no-fail-fast >"$work/run.log" 2>&1; then
		result="SURVIVED"
	else
		detail="$(sed -n 's/^---- \(.*\) stdout ----$/\1/p' "$work/run.log" | sort -u | paste -sd ' ' -)"
		result="CAUGHT"
		if [ -z "$detail" ]; then
			result="NO-TEST"
			detail="the run failed without a failing test"
		fi
	fi
	cp "$crate/$file" "$copy/$file"
	[ "$result" = "CAUGHT" ] || failures=$((failures + 1))
	printf '%-3s %-48s %-9s %s\n' "$((i + 1))" "${names[$i]}" "$result" "$detail"
done

echo "${#names[@]} mutants, $((${#names[@]} - failures)) caught, $failures not caught"
[ "$failures" -eq 0 ]
