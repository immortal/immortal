# The candidate is the release archive the rehearsal built, checked and unpacked.
. "$HOME/drills/lib.sh"
cd "$KIT"
grep "immortal-0.25.0-$TARGET.tar.gz\$" SHA256SUMS > one.sum; sha256sum -c one.sum
mkdir -p unpacked; tar -C unpacked -xzf "immortal-0.25.0-$TARGET.tar.gz"
ls -l "$CAND_DIR"
for b in immortal immortaldir immortalctl immortallog; do
    test "$("$CAND_DIR/$b" -V)" = "$b 0.25.0"
    test "$("$CAND_DIR/$b" --version)" = "$b 0.25.0 - $CAND"
done
# The previous version was built from source on this host.
mkdir -p "$PREV_DIR"
for b in immortal immortaldir immortalctl immortallog; do install -m 0755 "$HOME/immortal-912d90e-r/target/release/$b" "$PREV_DIR/$b"; "$PREV_DIR/$b" --version; done
cp -R "$HOME/immortal-912d90e-r/contrib" "$PREV_DIR/"
for p in "$DEFS" "$RUN" $BINS; do test ! -e "$p"; done
nothing_running
sudo install -d -m 0755 /usr/local/libexec /usr/local/libexec/drill-app $STATE $STATE/api $APPLOG
sudo install -m 0755 "$KIT/defs/heartbeat" /usr/local/libexec/drill-app/heartbeat
