# Vận hành trên Ubuntu 24.04

Xem [hướng dẫn lấy giá trị cho catcher.env](ENV_SETUP.md) để điền file cấu hình trước khi cài.

Dịch vụ chạy với user riêng và đọc cấu hình ở `/etc/oci-arm-catcher`. Chỉ cần ra ngoài qua HTTPS tới OCI và, nếu bật thông báo, tới Discord Notify MCP. Dùng public hoặc private subnet có sẵn. Bật `ASSIGN_PUBLIC_IP=true` nếu muốn VNIC chính nhận Public IPv4 ephemeral trên public subnet. Với `false`, dùng đường truy cập private như Jump Host. VCN, Internet Gateway, NAT, load balancer, backup, DNS và luật inbound được quản lý riêng trong OCI.

## 1. Chuẩn bị OCI

1. Trong OCI Console tạo compartment dành riêng cho catcher, một IAM group và một người dùng dịch vụ không thuộc nhóm Administrators. Xác minh tenancy ở **Billing & Cost Management → Subscriptions** và **Tenancy → Home Region**. Project yêu cầu OCI API xác nhận subscription duy nhất có `planType=FREE_TIER`, `upgradeState=PROMO` và home region trùng `REGION`. Nếu OCI từ chối hoặc thiếu trường, dry-run sẽ dừng.
2. Dùng **My profile → API keys → Add API key** cho người dùng chuyên dụng, đăng ký public key ký API. Có thể tạo RSA 2048 offline bằng `umask 077; openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out api.pem; openssl pkey -in api.pem -pubout -out api.pub`. Giữ private key ký API trên host và dùng một cặp SSH riêng cho instance. Signer hiện cần PEM đọc được không qua passphrase tương tác.
3. Tạo `oci.config` từ bản xem trước trong Console. Đặt đường dẫn tuyệt đối và region Singapore. Host service cần sở hữu file cấu hình và private key với mode `0600`; file SSH public key có thể đọc riêng bởi service. Khi xoay key, đăng ký public key mới, dừng service, thay hai file, chạy `check` và `dry-run`, tiếp tục trên cùng state, rồi thu hồi key cũ. [Oracle API Signing Key](https://docs.oracle.com/en-us/iaas/Content/API/Concepts/apisigningkey.htm)

```ini
[DEFAULT]
user=ocid1.user.oc1..replace
fingerprint=replace
tenancy=ocid1.tenancy.oc1..replace
region=ap-singapore-1
key_file=/etc/oci-arm-catcher/api.pem
```

### IAM

Ví dụ bên dưới dùng group `Catcher` và compartment `CatcherTarget` chứa instance, boot volume và subnet. Nếu subnet ở compartment khác, cấp các quyền mạng tương ứng ở compartment chứa subnet/VNIC theo cấu trúc OCI thực tế. Cài policy từ một tài khoản quản trị riêng. Dùng `check` và `dry-run` với user dịch vụ để xác minh các quyền đọc trước khi bật provisioner.

```text
Allow group Catcher to read instances in compartment CatcherTarget
Allow group Catcher to manage instances in compartment CatcherTarget where request.permission = 'INSTANCE_CREATE'
Allow group Catcher to read instance-images in tenancy
Allow group Catcher to read app-catalog-listing in tenancy
Allow group Catcher to use subnets in compartment CatcherTarget
Allow group Catcher to use vnics in compartment CatcherTarget
Allow group Catcher to use network-security-groups in compartment CatcherTarget
Allow group Catcher to read volume-family in compartment CatcherTarget
Allow group Catcher to read resource-availability in tenancy
```

Các quyền đọc region/AD và OSP Subscription Service phụ thuộc kiểu tenancy và policy được Oracle hỗ trợ. Nếu `dry-run` gặp 401/403 tại subscription, nhờ quản trị viên hoặc Oracle xác nhận quyền đọc cho `ListSubscriptions` của **OSP**. Quyền `organizations` của API Subscription Mapping là API khác. Giữ nguyên trạng thái dừng nếu không thể cấp quyền đọc phù hợp. Quyền Usage API chỉ cần khi bật `BILLING_MONITOR_ENABLED`; quyền cho truy vấn chi phí là `read usage-reports in tenancy`. Dry-run chỉ xác minh quyền đọc, OCI xác minh `INSTANCE_CREATE` và các quyền VNIC khi cấp phát. [Core IAM](https://docs.oracle.com/en-us/iaas/Content/Identity/Reference/corepolicyreference.htm), [Limits IAM](https://docs.oracle.com/en-us/iaas/Content/General/service-limits/overview.htm), [Usage API](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

### Quota và chi phí

Oracle Always Free công bố 1.500 OCPU-giờ, 9.000 GB-giờ RAM mỗi tháng và 200 GB boot + block dùng chung. Bảng giá ASEAN ghi 100 GB cho SKU Block Volume Free; catcher dùng 100 GB giới hạn vận hành, cộng toàn bộ AD theo số liệu Limits của root compartment. Kiểm tra trong Console xem instance và boot volume được đánh dấu Always Free. Dung lượng còn lại và trạng thái subscription được kiểm tra trước từng lần gửi, nhưng đây là các phép đọc riêng lẻ; thao tác đồng thời của người dùng khác có thể thay đổi kết quả. Catcher giới hạn A1 Flex, Ubuntu platform ARM 22.04/24.04 và boot Balanced 10 VPUs/GB. Nếu yêu cầu Public IP, Catcher xác minh subnet có IPv4 và cho phép cấp Public IP. OCI cấp một IPv4 ephemeral cùng VNIC chính và công bố địa chỉ này không có phí riêng. Outbound có hạn mức Free Tier riêng 10 TB/tháng. [Cấp địa chỉ khi launch](https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/assign-public-ip-instance-launch.htm) · [Hướng dẫn VCN của Oracle](https://blogs.oracle.com/developers/setting-up-a-virtual-cloud-network-vcn-in-oci) Giá trị khác ngoài phạm vi đã xác minh sẽ bị từ chối. [Always Free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm), [Bảng giá ASEAN, SKU B91445](https://www.oracle.com/asean/a/ocom/docs/corporate/pricing/oracle-paas-and-iaas-global-price-list.pdf), [Boot Volume Performance](https://docs.oracle.com/en-us/iaas/Content/Block/Concepts/blockvolumeperformance.htm)

Ví dụ quota cho 1 OCPU, 6 GB, boot 50 GB. Dùng Quotas Console để xác minh tên service/quota và thu hẹp điều kiện theo Singapore/AD. Quota cấp AD được áp dụng theo từng AD; vẫn kiểm tra tổng tenancy.

```text
set compute-core quota standard-a1-core-count to 1 in compartment CatcherTarget
set compute-memory quota standard-a1-memory-count to 6 in compartment CatcherTarget
set block-storage quota total-storage-gb to 50 in compartment CatcherTarget
```

Tạo Budget Alert theo compartment với ngưỡng chi phí thực tế thấp phù hợp và email trực vận hành. Budget là giới hạn mềm và được đánh giá định kỳ. Theo dõi cả jump host, NAT/egress, volume bỏ lại, backup, Marketplace, logging và tài nguyên tạo ngoài catcher. Nếu bật Usage API, khi có công việc OCI đến hạn catcher đọc hai ngày UTC hoàn chỉnh gần nhất, tối đa một lần mỗi 24 giờ. Chi phí dương được ghi và làm dừng hunt. Kết quả trống, thiếu quyền hoặc tiền tệ khác USD được coi là không rõ. Free Tier có thể không hiển thị billing, và dữ liệu có độ trễ. [Compartment Quotas](https://docs.oracle.com/en-us/iaas/Content/Quotas/Concepts/quota_policy_syntax.htm), [Budget Alerts](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/budgetsoverview.htm), [Billing theo loại tài khoản](https://docs.oracle.com/en-us/iaas/Content/GSG/Concepts/console_topic-AccountCenter-Billing.htm)

## 2. Build và cài file

Build checkout này trên Linux cùng kiến trúc với host dịch vụ. Cần Rust stable hỗ trợ edition 2024, tối thiểu 1.92 theo manifest, và công cụ C/linker cho `ring`. Python 3 cần cho integration test; tiến trình vận hành chỉ chạy binary. Chạy các bước kiểm thử trong [README](../README.md#development--tests) trước khi cài.

```bash
cargo build --release --locked
id -u oci-arm-catcher >/dev/null 2>&1 || sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin oci-arm-catcher
sudo install -m 0755 target/release/oci-arm-catcher /usr/local/bin/oci-arm-catcher
sudo install -d -o root -g oci-arm-catcher -m 0750 /etc/oci-arm-catcher
sudo test -e /etc/oci-arm-catcher/api.pem || \
  sudo install -o oci-arm-catcher -g oci-arm-catcher -m 0600 ./api.pem /etc/oci-arm-catcher/api.pem
sudo test -e /etc/oci-arm-catcher/oci.config || \
  sudo install -o oci-arm-catcher -g oci-arm-catcher -m 0600 ./oci.config /etc/oci-arm-catcher/oci.config
sudo test -e /etc/oci-arm-catcher/ssh.pub || \
  sudo install -o root -g oci-arm-catcher -m 0640 ./ssh.pub /etc/oci-arm-catcher/ssh.pub
sudo test -e /etc/oci-arm-catcher/catcher.env || \
  sudo install -o root -g oci-arm-catcher -m 0640 .env.example /etc/oci-arm-catcher/catcher.env
sudo install -m 0644 deploy/oci-arm-catcher.service deploy/oci-arm-catcher-notify.service deploy/oci-arm-catcher-notify.timer /etc/systemd/system/
sudo install -D -m 0644 deploy/journald-limits.conf /etc/systemd/journald@oci-arm-catcher.conf.d/limits.conf
sudo systemctl daemon-reload
```

## 3. Discovery, kết nối và dry-run

Thay `<compartment-OCID>` bằng compartment đã tạo. Copy các OCID và AD từ output vào file mẫu đang dùng. Đặt `SSH_KEY_FILE=/etc/oci-arm-catcher/ssh.pub`. Bỏ `--private` trong lệnh `discover` nếu dùng public subnet. Giữ `STATE_DIR` hiện có khi nâng cấp. Trên bản cài mới, có thể bỏ biến này để cả hai unit dùng `StateDirectory=oci-arm-catcher`.

```bash
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config check
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config \
  --env-file /etc/oci-arm-catcher/catcher.env discover --private --compartment-id '<compartment-OCID>'
sudoedit /etc/oci-arm-catcher/catcher.env
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config \
  --env-file /etc/oci-arm-catcher/catcher.env dry-run
```

`dry-run` đọc account, region, image, subnet và limits, rồi thoát. Nó không gửi LaunchInstance, không thay journal và không gửi Discord. Bản triển khai giám sát `RUNNING`, boot volume và VNIC qua API trước khi báo thành công. `RUNNING` là trạng thái OCI, chưa kiểm tra cloud-init hay kết nối SSH. Sau khi lấy địa chỉ trong Console, dùng `ssh -J jump-user@jump-host ubuntu@instance-private-ip` cho đường private hoặc `ssh ubuntu@instance-public-ip` nếu đã cấu hình route và luật ingress tương ứng.

## 4. Discord Notify MCP

Endpoint trả HTTP 401 khi thiếu bearer và công bố OAuth metadata với scope `mcp`, PKCE S256, authorization code và refresh token. Lấy access token bằng quy trình do chủ Discord Notify cung cấp. Với token ngắn hạn, quy trình cấp lại/refresh và thay file phải do hệ thống quản lý credential thực hiện. Catcher đọc token mới mỗi lần chạy timer. Dịch vụ systemd đọc token qua `LoadCredential`. Khi chạy thủ công, có thể dùng `MCP_TOKEN_FILE`, biến môi trường `MCP_TOKEN` hoặc `MCP_TOKEN` trong file cấu hình riêng mode `0600`. Chi tiết ở [hướng dẫn biến môi trường](ENV_SETUP.md#5-discord-notify-mcp).

```bash
sudo test -e /etc/oci-arm-catcher/mcp-token || \
  sudo install -o root -g root -m 0600 /path/to/private/token /etc/oci-arm-catcher/mcp-token
sudo systemd-run --wait --pipe \
  --property=User=oci-arm-catcher --property=Group=oci-arm-catcher \
  --property=LoadCredential=mcp-token:/etc/oci-arm-catcher/mcp-token \
  /usr/local/bin/oci-arm-catcher --env-file /etc/oci-arm-catcher/catcher.env check-notify
```

`check-notify` xác minh schema và đọc route `custom` qua `list_agents`. Sau khi lệnh thành công, đặt `NOTIFICATION_ENABLED=true` để timer xử lý hàng đợi. Khi dùng nguồn token khác với unit mặc định, chạy `sudo systemctl edit oci-arm-catcher-notify.service` và thêm `[Service]` cùng dòng trống giá trị `LoadCredential=` để gỡ khai báo mặc định. Đặt `MCP_TOKEN_FILE` trong `catcher.env` và cho user dịch vụ sở hữu file được trỏ đến với mode `0600`. Nếu đặt trực tiếp `MCP_TOKEN` trong `catcher.env`, toàn bộ file cần thuộc user dịch vụ và có mode `0600`. Sau khi áp dụng drop-in, chạy `sudo systemctl daemon-reload`. [OAuth metadata](https://github-discord-notify-bot.onrender.com/.well-known/oauth-protected-resource/mcp)

Worker lưu `jobId` dạng số và chỉ tăng con trỏ sau khi `get_notification_status` trả về `completed` cho đúng job. Nếu mất phản hồi enqueue, lần chạy timer sau dùng lại cùng endpoint, agent và idempotency key để lấy job đã có. Cơ chế này cần cơ sở dữ liệu idempotency của Discord Notify được giữ qua restart. Job `failed`, job không còn tra được, hoặc journal cũ có lần gửi đang dở đều cần người vận hành đối chiếu với server trước khi tiếp tục. Giữ nguyên journal khi kiểm tra, dùng key `oci-arm-catcher-<run_id>-<offset>` để tra giao dịch cũ. Journal cũ ở trạng thái chờ gửi tiếp tục từ offset đã lưu. [Discord Notify source](https://github.com/duyaivy/github-notifications-bot)

## 5. Start, stop và xem log

Sau khi dry-run đạt và bạn muốn bắt đầu cấp phát thật, bật service. Bật timer thông báo riêng sau khi kiểm tra MCP thành công.

```bash
sudo systemctl enable --now oci-arm-catcher.service
sudo systemctl enable --now oci-arm-catcher-notify.timer
sudo systemctl status oci-arm-catcher.service
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher.service -f
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher-notify.service
sudo systemctl stop oci-arm-catcher.service
sudo systemctl start oci-arm-catcher.service
sudo systemctl restart oci-arm-catcher.service
```

Systemd dùng namespace journal riêng với giới hạn 32 MB, file 8 MB và giữ tối đa 14 ngày. Timer cứ hai phút thử chuyển thông báo và đọc trạng thái delivery; lỗi MCP chỉ ảnh hưởng worker. Có thể gọi `sudo systemctl start oci-arm-catcher-notify.service` để đẩy hàng đợi. Restart dịch vụ hunt tiếp tục journal cũ và giữ thời điểm retry, thời lượng, bộ đếm và pending token. Deadline tính cả thời gian host tắt. Dùng một host, một user dịch vụ và một thư mục state duy nhất; filesystem cục bộ bền vững. Giữ hostname/clock đồng bộ. Khi đã hoàn tất, hết giới hạn, dừng do quota/tài khoản hoặc lỗi nghiêm trọng, journal vẫn là terminal qua reboot. Service đặt `Restart=no`.

## 6. Cập nhật, rollback và phục hồi

1. Build và kiểm thử bản mới ở đường dẫn riêng. Stop cả provisioner và timer. Giữ binary hiện tại và sao lưu nguyên trạng thư mục `/var/lib/oci-arm-catcher` sau khi dừng service thông báo nếu đang chạy. Journal có token OCI, tên instance và OCID; giữ bản sao ở chế độ riêng tư.
2. Cài binary mới ở đường dẫn tạm cạnh binary hiện tại, dùng `sudo mv` để thay file nguyên tử. Chạy `check`, `dry-run`, `check-notify` và tiếp tục trên journal hiện hành. Nếu phiên bản mới từ chối schema/binding, dừng và kiểm tra thay đổi trước khi khởi động.
3. Khi rollback, stop cả hai dịch vụ một lần nữa, khôi phục binary đã kiểm thử và giữ journal/cursor mới nhất nếu tương thích. Bản snapshot cũ có thể thiếu lần tạo đã gửi hoặc thông báo đã giao. Chỉ khôi phục snapshot sau khi đối chiếu với OCI và server notify; tuyệt đối tránh rollback bằng binary upstream không biết journal mới.
4. Khi có pending token hết hạn, lỗi nghiêm trọng hoặc cấu hình đích đổi, mở OCI Console và đối chiếu instance theo tên, freeform tag `oci-arm-catcher-request` (SHA-256 của token), AD, volumes và Audit. Kiểm tra cả instance đã bị terminate, volume còn lại và các quota trước khi tạo hunt mới. Khi đã xác minh và có chủ đích chạy mới, lưu nguyên thư mục state và tạo lại state sạch bằng systemd. Giữ đồng thời cả `hunt.json` và `notify.json` của run cũ để đối chiếu hoặc xử lý outbox.
5. Với lần gửi Discord đang dở trong journal cũ, dừng timer và worker, rồi sao lưu `notify.json`. Nhờ chủ Discord Notify tra key từ `run_id` và `offset` trên endpoint đã nhận lần gửi. Khi họ xác nhận đúng job, giữ nguyên `run_id`, `offset` và `submitted=true`, điền `endpoint` và `job_id` dạng số rồi đặt `notification_id=null`. Nếu họ xác nhận chưa từng nhận lần gửi, đặt `submitted=false` và các trường `endpoint`, `job_id`, `notification_id` thành `null` để timer thử lại cùng key. Giữ file thuộc user dịch vụ với mode `0600`. Nếu server chưa xác nhận được, giữ nguyên con trỏ để tránh gửi trùng.
