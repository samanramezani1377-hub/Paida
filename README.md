# Paida

نمونه اولیه موتور جست‌وجوی مستقل وب ایران. مشخصات در `docs/`.

```sh
cargo run --release -- seed seeds/seeds.txt
cargo run --release -- crawl --max-pages 1000
cargo run --release -- search "تشک طبی"
cargo run --release -- serve      # GET /search?q=...
cargo run --release -- expand --limit 100   # افزودن دامنه‌های .ir کشف‌شده
cargo run --release -- check      # بررسی دسترسی؛ از داخل ایران اجرا شود
cargo run --release -- stats
cargo run --release -- eval queries/sample.tsv   # هر خط: عبارت<TAB>بخش‌های قابل‌قبول URL با |
```

صفحه جست‌وجو بعد از `serve` روی `http://127.0.0.1:8080/` است.

هر push تست‌ها، clippy و قالب‌بندی را در GitHub Actions اجرا می‌کند.

داده‌های خزیده‌شده در artifact با نام `paida-data` جمع می‌شوند (نگهداری ۹۰ روز). هر اجرای Measure آن را بازیابی، تکمیل و دوباره ذخیره می‌کند.

برای فقط جمع‌آوری داده: Actions ← Crawl ← Run workflow (پیش‌فرض ۶۰ دقیقه). Crawl و Measure هم‌زمان اجرا نمی‌شوند.

گزارش‌ها روی شاخه‌ی `reports`: `search.md` (خروجی جست‌وجو) و `judged.md` (داوری محتوای نتایج با یک مدل، بدون فهرست سایت مورد انتظار).
