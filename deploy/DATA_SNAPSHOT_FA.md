# مدیریت نسخه داده، Snapshot و Rollback در VPS

این ابزار اولین لایه اجرایی چرخه حفاظت داده Paida است. همه عملیات تغییر داده با قفل سراسری انجام می‌شوند و برای سازگاری SQLite و Tantivy سرویس Paida موقتاً متوقف می‌شود. در نتیجه در زمان ساخت Snapshot یا Rollback، جست‌وجو برای مدت عملیات در دسترس نخواهد بود؛ این توقف کوتاه و صریح از کپی ناسازگار index جلوگیری می‌کند.

## نصب و مسیرها

اسکریپت نصب، `paida-data` را در `/usr/local/sbin` نصب می‌کند. مسیر پیش‌فرض Snapshotها `/var/lib/paida/snapshots` است و فقط دو نسخه آخر نگهداری می‌شوند. مسیرها از متغیرهای `PAIDA_DATA_DIR`، `PAIDA_SNAPSHOT_DIR`، `PAIDA_SERVICE` و `PAIDA_KEEP_DATA_SNAPSHOTS` قابل تنظیم‌اند.

## فرمان‌ها

- `sudo paida-data snapshot [label]`: توقف کنترل‌شده سرویس، checkpoint کردن WAL، کپی کامل SQLite و Tantivy، بررسی سلامت SQLite، وجود index و ساخت SHA-256 manifest؛ سپس فعال‌سازی Snapshot و نگهداری دو نسخه.
- `sudo paida-data list`: فهرست Snapshotها.
- `sudo paida-data verify <name>`: بررسی checksum تمام فایل‌ها و اجرای SQLite integrity_check.
- `sudo paida-data rollback <name>`: اعتبارسنجی نسخه مقصد، ساخت نسخه حفاظتی از داده فعلی، تعویض داده در زمان توقف سرویس و سپس تلاش برای راه‌اندازی و Health Check.

اگر سرویس قبل از عملیات فعال نبوده باشد، ابزار آن را خودکار روشن نمی‌کند. اگر سرویس فعال بوده و پس از عملیات Health Check نگذرد، خطای بحرانی چاپ می‌شود و باید لاگ systemd بررسی شود.

## محدودیت‌های این مرحله

- Snapshot محلی روی همان دیسک است و جایگزین Backup خارج از VPS نیست.
- این نسخه عملیات Snapshot را از CLI در اختیار مدیر root قرار می‌دهد؛ اتصال کامل دکمه‌ها و وضعیت Job به پنل هنوز نیازمند تکمیل API و UI است.
- توقف سرویس برای سازگاری Tantivy عمداً باعث downtime می‌شود. Snapshot آنلاین بدون توقف، تا زمان وجود قفل هماهنگ‌کننده مشترک بین Crawl، Reindex و SearchIndex مجاز نیست.
- این ابزار جایگزین تست Restore روی VPS واقعی نیست. قبل از استفاده عملی باید ابتدا Snapshot آزمایشی ساخته و صحت آن در محیط جداگانه بررسی شود.
