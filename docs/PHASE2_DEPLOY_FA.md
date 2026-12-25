# فاز دوم: انتقال و استقرار Paida روی VPS

این سند جایگزین چک‌لیست قدیمی Docker Compose شده است. معماری اجرایی فعلی پروژه مبتنی بر **systemd** است؛ سرویس جست‌وجو، پنل خصوصی و ابزارهای عملیاتی از مسیرهای نصب و Release مدیریت می‌شوند.

## مرجع اجرایی

راهنمای کامل و به‌روز نصب، انتقال دیتاست، ایجاد مدیر، به‌روزرسانی، بازیابی، WireGuard و همگام‌سازی دو نسل داده:

- `deploy/README_FA.md`

برای نصب اولیه:

```bash
curl -fsSL https://raw.githubusercontent.com/samanramezani1377-hub/Paida/main/deploy/install.sh | sudo bash
```

انتشار نسخه فقط از GitHub Actions و به‌صورت دستی انجام می‌شود. نصب روی VPS از Release منتشرشده با `paida-update` انجام می‌شود؛ اجرای Release به‌تنهایی VPS را تغییر نمی‌دهد.

## ساختار داده و پشتیبان‌گیری

- دیتاست اصلی Search در نسل فعال و یک نسخهٔ قبلی نگه‌داری می‌شود.
- دیتاست متادیتای تصاویر و ویدیوها مستقل از نسل اصلی Search است و با `paida-media-data` یک نسخهٔ فعال و یک نسخهٔ قبلی دارد.
- عملیات Snapshot/Restore باید با ابزارهای رسمی انجام شود؛ کپی مستقیم SQLite زنده و فایل‌های Tantivy ممنوع است.
- پشتیبان خارج از VPS و آزمون Restore از مقصد خارجی، جدا از Snapshot محلی، هنوز نیازمند پیکربندی مقصد است.

دستورهای دیتاست رسانه:

```bash
sudo paida-media-data status
sudo paida-media-data snapshot
sudo paida-media-data verify active
sudo paida-media-data verify backup
sudo paida-media-data rollback
```

## سلامت سرویس

- `/health`: فقط زنده‌بودن فرایند و نسخه را می‌سنجد.
- `/ready`: دیتابیس Search، اجرای Query واقعی، دیتابیس رسانه و بازشدن ایندکس‌های تصاویر و ویدیوها را بررسی می‌کند.

## سیاست تغییرات

عملیات نصب یا انتقال نباید دیتاست فعال را بدون Snapshot معتبر بازنویسی کند. تغییرات عملیاتی روی VPS فقط پس از انتشار Release و با اقدام صریح مدیر انجام می‌شود. CI و تست‌های GitHub جای آزمون نهایی شبکه، دیسک و systemd روی VPS واقعی را نمی‌گیرند.
