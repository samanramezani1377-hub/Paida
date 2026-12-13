# Paida

نمونه اولیه موتور جست‌وجوی مستقل وب ایران. مشخصات در `docs/`.

```sh
cargo run --release -- seed seeds/seeds.txt
cargo run --release -- crawl --max-pages 1000
cargo run --release -- search "تشک طبی"
cargo run --release -- serve      # GET /search?q=...
cargo run --release -- check      # بررسی دسترسی؛ از داخل ایران اجرا شود
cargo run --release -- stats
cargo run --release -- eval queries.tsv   # هر خط: عبارت<TAB>بخشی از URL مورد انتظار
```

هر push تست‌ها، clippy و قالب‌بندی را در GitHub Actions اجرا می‌کند.
