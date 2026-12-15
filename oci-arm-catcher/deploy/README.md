# Vận hành trên Ubuntu 24.04

Xem [hướng dẫn lấy giá trị cho catcher.env](ENV_SETUP.md) để điền file cấu hình trước khi cài.

Dịch vụ chạy với user riêng và đọc cấu hình ở `/etc/oci-arm-catcher`. Chỉ cần ra ngoài qua HTTPS tới OCI và, nếu bật thông báo, tới Discord Notify MCP. Dùng public hoặc private subnet có sẵn. Bật `ASSIGN_PUBLIC_IP=true` nếu muốn VNIC chính nhận Public IPv4 ephemeral trên public subnet. Với `false`, dùng đường truy cập private như Jump Host. VCN, Internet Gateway, NAT, load balancer, backup, DNS và luật inbound được quản lý riêng trong OCI.

## 1. Chuẩn bị OCI

1. Trong OCI Console tạo compartment dành riêng cho catcher, một IAM group và một người dùng dịch vụ riêng với quyền tối thiểu. Xác minh tenancy ở **Billing & Cost Management → Subscriptions** và **Tenancy → Home Region**. Chế độ mặc định yêu cầu OSP báo đúng một subscription `FREE_TIER/PROMO` hoặc `PAYG/UPGRADED`. Bot đọc home region trực tiếp từ OCI ở cả hai chế độ. [OSP SubscriptionSummary](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/osp_gateway/models/oci.osp_gateway.models.SubscriptionSummary.html)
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

Nếu IAM user nhận 404 `NotAuthorizedOrNotFound` từ `OSP.ListSubscriptions`, giữ quyền hiện tại của bot. Quản trị viên xác minh PAYG trong Console và có thể chủ động đặt `SUBSCRIPTION_VERIFICATION=manual-payg` cùng tenancy, home region và thời hạn xác nhận. Giữ `catcher.env` thuộc `root:oci-arm-catcher` với mode `0640` khi token Discord được đọc qua `LoadCredential` hoặc file riêng. API key trên VPS tiếp tục thuộc user dịch vụ. [Cấu hình xác minh thủ công](ENV_SETUP.md#2-xác-minh-payg-và-cấu-hình-billing)

Với PAYG, bật `BILLING_MONITOR_ENABLED=true`, đặt `BILLING_CURRENCY` đúng với Usage API và cấp `Allow group Catcher to read usage-report in tenancy` để truy vấn `COST`. Trên Free Tier, quyền này chỉ cần khi dùng monitor. Dry-run kiểm tra quyền đọc. OCI xác minh `INSTANCE_CREATE` và các quyền VNIC lúc cấp phát. Log có tên thao tác như `Identity.ListRegionSubscriptions`, `OSP.ListSubscriptions`, `UsageApi.RequestSummarizedUsages` và `Limits.GetResourceAvailability`. Dùng HTTP status, code và `opc_request_id` để đối chiếu lỗi API. [Core IAM](https://docs.oracle.com/en-us/iaas/Content/Identity/Reference/corepolicyreference.htm) · [Limits IAM](https://docs.oracle.com/en-us/iaas/Content/General/service-limits/overview.htm) · [Usage API](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

### Quota và chi phí

Oracle Always Free công bố 1.500 OCPU-giờ, 9.000 GB-giờ RAM A1 mỗi tháng và 200 GB boot + block dùng chung. Catcher áp trần 2 A1 OCPU, 12 GB RAM và 100 GB boot + block cho tổng usage của root compartment qua các AD trong home region. Trước mỗi lần cấp phát, catcher còn xác minh quota ở compartment đích, Ubuntu platform ARM 22.04/24.04, tương thích A1 Flex và subnet. Boot volume dùng Balanced 10 VPUs/GB. Cấp IPv4 ephemeral cần subnet hỗ trợ IPv4 công cộng. Lưu lượng outbound có hạn mức riêng 10 TB/tháng. Kiểm tra nhãn Always Free của instance và boot volume trong Console. Usage đã tích lũy trước đó và các thao tác đồng thời của người dùng khác có thể ảnh hưởng khoản miễn phí theo tháng. [Always Free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm) · [Boot Volume Performance](https://docs.oracle.com/en-us/iaas/Content/Block/Concepts/blockvolumeperformance.htm) · [Cấp IPv4 khi launch](https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/assign-public-ip-instance-launch.htm)

Ví dụ quota cho 1 OCPU, 6 GB, boot 50 GB. Dùng Quotas Console để xác minh tên service/quota và thu hẹp điều kiện theo Singapore/AD. Quota cấp AD được áp dụng theo từng AD; vẫn kiểm tra tổng tenancy.

```text
set compute-core quota standard-a1-core-count to 1 in compartment CatcherTarget
set compute-memory quota standard-a1-memory-count to 6 in compartment CatcherTarget
set block-storage quota total-storage-gb to 50 in compartment CatcherTarget
```

Giữ OCI Budget và các cảnh báo hiện có. Budget là giới hạn mềm. Billing Monitor truy vấn chi phí thực tế của tenancy theo ngày UTC và SKU trong phần tháng đã kết thúc, với tối thiểu ba ngày nhìn lại qua ranh giới tháng. Khi có baseline, truy vấn thêm chiều resource ID. PAYG kiểm tra trước mỗi lần gửi yêu cầu cấp phát. Free Tier kiểm tra tối đa mỗi 24 giờ khi bật monitor. Dữ liệu rỗng, thiếu quyền, tiền tệ khác cấu hình hoặc phản hồi không hợp lệ chặn cấp phát PAYG. HTTP 429 áp dụng backoff hiện có. Mỗi dòng dương chưa được duyệt làm dừng hunt, ghi `cost_risk` và đưa cảnh báo vào hàng đợi Discord. [Compartment Quotas](https://docs.oracle.com/en-us/iaas/Content/Quotas/Concepts/quota_policy_syntax.htm) · [Budget Alerts](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/budgetsoverview.htm)

Dừng hunt chỉ dừng bot gửi yêu cầu cấp phát. Instance, boot volume và tài nguyên khác giữ nguyên trạng thái trong OCI. Dữ liệu Cost Analysis có thể trễ tới 48 giờ và monitor của catcher chạy đến khi hunt kết thúc. Sau đó, dùng OCI Budget và Cost Analysis để theo dõi chi phí của VPS và các tài nguyên khác. [OCI Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

## 2. Build và cài file

Build checkout này trên Linux cùng kiến trúc với host dịch vụ. Cần Rust stable hỗ trợ edition 2024, tối thiểu 1.92 theo manifest, và công cụ C/linker cho `ring`. Python 3 cần cho integration test; tiến trình vận hành chỉ chạy binary. Chạy các bước kiểm thử trong [README](../README.md#development--tests) trước khi cài.

```bash
CARGO_PROFILE_RELEASE_LTO=false cargo build --release --locked --jobs 1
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

`dry-run` đọc account, region, image, subnet, limits và billing nếu bật. Bản triển khai giám sát `RUNNING`, boot volume và VNIC qua API trước khi báo thành công. Sau khi cloud-init hoàn thành và đã cấu hình route cùng ingress phù hợp, dùng `ssh -J jump-user@jump-host ubuntu@instance-private-ip` cho đường private hoặc `ssh ubuntu@instance-public-ip` cho đường công cộng.

## 4. Discord Notify MCP

Endpoint trả HTTP 401 khi thiếu bearer và công bố OAuth metadata với scope `mcp`, PKCE S256, authorization code và refresh token. Lấy access token bằng quy trình do chủ Discord Notify cung cấp. Với token ngắn hạn, quy trình cấp lại/refresh và thay file phải do hệ thống quản lý credential thực hiện. Catcher đọc token mới mỗi lần chạy timer. Dịch vụ systemd đọc token qua `LoadCredential`. Khi chạy thủ công, có thể dùng `MCP_TOKEN_FILE`, biến môi trường `MCP_TOKEN` hoặc `MCP_TOKEN` trong file cấu hình riêng mode `0600`. Chi tiết ở [hướng dẫn biến môi trường](ENV_SETUP.md#6-discord-notify-mcp).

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

### Sao lưu và build trên VPS 1 GB

Chạy trong thư mục chứa `Cargo.toml`. Ví dụ dùng đường dẫn từ các unit trong repository. Nếu VPS đã cấu hình `STATE_DIR` hoặc đường dẫn khác, dùng đúng đường dẫn đang chạy. Giữ bản sao lưu riêng tư vì journal chứa pending token và OCID.

```bash
sudo systemctl stop oci-arm-catcher-notify.timer
sudo systemctl stop oci-arm-catcher.service oci-arm-catcher-notify.service
catcher_state=/var/lib/oci-arm-catcher
catcher_backup="/var/backups/oci-arm-catcher-$(date -u +%Y%m%dT%H%M%SZ)"
sudo install -d -m 0700 "$catcher_backup"
sudo cp -a "$catcher_state" "$catcher_backup/state"
sudo cp -a /usr/local/bin/oci-arm-catcher /etc/oci-arm-catcher/catcher.env "$catcher_backup/"
git pull --ff-only origin main
free -h
swapon --show
CARGO_PROFILE_RELEASE_LTO=false cargo build --release --locked --jobs 1
```

Nếu VPS thiếu bộ nhớ khi build, dùng swap tạm 2 GB khi còn đủ dung lượng đĩa và `/swapfile-oci-catcher-build` chưa tồn tại. Chạy lại cùng lệnh build sau khi bật swap.

```bash
sudo test ! -e /swapfile-oci-catcher-build &&
  sudo fallocate -l 2G /swapfile-oci-catcher-build &&
  sudo chmod 0600 /swapfile-oci-catcher-build &&
  sudo mkswap /swapfile-oci-catcher-build &&
  sudo swapon /swapfile-oci-catcher-build
```

Sau khi build xong, nếu đã tạo swap tạm bằng các lệnh trên, tắt swap với `sudo swapoff /swapfile-oci-catcher-build` rồi xóa file bằng `sudo rm /swapfile-oci-catcher-build`.

### Kiểm tra, phục hồi journal và chạy lại

Cấp quyền Cost Analysis ở mục IAM. Dùng `sudoedit` để bật monitor, đặt `BILLING_CURRENCY=SGD` nếu OCI trả SGD và điền xác nhận thủ công nếu OSP của tài khoản dịch vụ không dùng được. Nếu Cost Analysis đã ghi nhận khoản lịch sử, quản trị viên xác minh từng dòng rồi thêm baseline. Giữ cấu hình đích, retry, `STATE_DIR` và tích hợp Discord đang dùng. Mục tiêu hiện tại gồm `VM.Standard.A1.Flex`, 1 OCPU, 6 GB RAM, boot 50 GB và một instance. Kiểm tra route Discord bằng `check-notify` ở mục 4 nếu thay credential. [Các biến xác nhận PAYG và baseline](ENV_SETUP.md#2-xác-minh-payg-và-cấu-hình-billing)

```bash
sudo install -m 0755 target/release/oci-arm-catcher /usr/local/bin/oci-arm-catcher.new
sudo mv /usr/local/bin/oci-arm-catcher.new /usr/local/bin/oci-arm-catcher
sudoedit /etc/oci-arm-catcher/catcher.env

catcher_cli() {
  sudo -u oci-arm-catcher env STATE_DIRECTORY="$catcher_state" \
    /usr/local/bin/oci-arm-catcher \
    --env-file /etc/oci-arm-catcher/catcher.env \
    --oci-config /etc/oci-arm-catcher/oci.config "$@"
}
catcher_cli dry-run
```

Nếu journal hiện là `cost_risk`, kiểm tra nguyên nhân trong journal hệ thống và Cost Analysis trước khi chạy `resume`. Lệnh khóa journal, xác minh lại subscription, image, subnet, quota và mẫu chi phí mới, rồi chỉ gỡ trạng thái dừng khi đạt. Khi đã có instance phù hợp, lệnh tính quota cho phần còn thiếu. Nếu `dry-run` báo hết quota vì giả định phải tạo đủ instance mới, đối chiếu instance và pending token với OCI trước khi dùng `resume`. Lệnh giữ run ID, bộ đếm, pending token, thông báo và con trỏ gửi. Nếu thời lượng cũ đã hết, lệnh mở một cửa sổ thời lượng mới và giữ nguyên giới hạn tổng số lần thử.

```bash
# Chỉ chạy dòng này với journal cost_risk sau khi đã xử lý nguyên nhân dừng.
catcher_cli resume
sudo systemctl start oci-arm-catcher-notify.timer
sudo systemctl restart oci-arm-catcher.service
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher.service -f
```

Chỉ restart hunt sau khi xác minh thành công. Nếu `resume` báo còn thời gian backoff, chờ mốc retry đã lưu. Nếu token gần hết hạn và chưa tìm thấy instance phù hợp, đối chiếu tên, tag `oci-arm-catcher-request` (SHA-256 của token), AD, volumes và OCI Audit. Quy trình đối chiếu này cũng áp dụng cho lỗi nghiêm trọng hoặc khi muốn đổi cấu hình đích. Nếu cần bắt đầu hunt mới sau khi đối chiếu, lưu cả `hunt.json` và `notify.json` cùng nhau để giữ lịch sử và xử lý outbox cũ.

### Rollback

Khôi phục binary và env đã sao lưu, giữ journal và con trỏ thông báo mới nhất. Snapshot cũ có thể thiếu một lần tạo đã gửi hoặc một thông báo đã giao. Chỉ dùng snapshot sau khi đã đối chiếu với OCI và Discord Notify. Trên VPS cần xác nhận thủ công hoặc billing SGD, giữ provisioner ở trạng thái dừng sau khi rollback về bản chỉ hỗ trợ PAYG qua OSP với billing USD.

```bash
sudo systemctl stop oci-arm-catcher-notify.timer
sudo systemctl stop oci-arm-catcher.service oci-arm-catcher-notify.service
sudo cp -a "$catcher_backup/oci-arm-catcher" /usr/local/bin/oci-arm-catcher.rollback
sudo mv /usr/local/bin/oci-arm-catcher.rollback /usr/local/bin/oci-arm-catcher
sudo cp -a "$catcher_backup/catcher.env" /etc/oci-arm-catcher/catcher.env
sudo systemctl start oci-arm-catcher-notify.timer
```

Với lần gửi Discord đang dở, dừng timer và worker rồi sao lưu `notify.json`. Nhờ chủ Discord Notify tra key từ `run_id` và `offset` trên endpoint đã nhận lần gửi. Khi họ xác nhận đúng job, giữ nguyên `run_id`, `offset` và `submitted=true`, điền `endpoint` và `job_id` dạng số rồi đặt `notification_id=null`. Nếu họ xác nhận chưa từng nhận lần gửi, đặt `submitted=false` và các trường `endpoint`, `job_id`, `notification_id` thành `null` để timer thử lại cùng key. Giữ file thuộc user dịch vụ với mode `0600`. Khi server chưa xác nhận được, giữ nguyên con trỏ để tránh gửi trùng.
