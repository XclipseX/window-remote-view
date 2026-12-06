---
type: adr
date: 2026-12-06
status: accepted
---
# ADR-0014: tự chữa khối đứng hình (intra refresh + IDR theo gap) và `RV_GPU_SYNC` mặc định TẮT

## Bối cảnh
GOP vô hạn + IDR theo yêu cầu: bất kỳ khung P mất/bỏ/sai thứ tự đều để lại vùng hỏng vô thời hạn ([[bugs/2026-12-06-frozen-block-reference-corruption]]). Benchmark 13:11 cho thấy chờ GPU (`RV_GPU_SYNC`, commit 757c779) tốn nhiều (capture+convert ~0,8 -> ~3,8 ms; 3D riêng 0,5% -> 4,3%; scroll 1% low 71 -> 36 fps; khung trễ 0,4% -> 3,4%) trong khi bài kiểm xé hình thấy 0 khung xé khi tắt.

## Quyết định
1. Ba lớp: (a) phát hiện + xin IDR ở mọi điểm mất khung (client cả USB; host bỏ delta tới IDR); (b) intra refresh AMF (mặc định bật, chu kỳ 120 khung, tự lùi khi driver từ chối); (c) IDR định kỳ 5 s chỉ khi không có intra refresh và bitrate >= 20 Mbps. Không đổi profile/preset/usage/chất lượng.
2. `RV_GPU_SYNC` mặc định TẮT (`RV_GPU_SYNC=1` bật). Giữ nguyên slot lease (rẻ, chống ghi đè texture khi AMF còn đọc). Bench: pha `tear/B` nay là "sync BẬT" để thấy giá. Không làm chờ không-quay (non-spinning) vì chờ vẫn là chi phí độ trễ; chỉ bật lại nếu bench tear báo xé thật.
3. Bench có A/B `gradient/F` (intra refresh tắt) để đo giá bitrate.

## Hệ quả
- Intra refresh làm bitrate/khung hơi phẳng hơn, giảm đỉnh IDR; giá thật cần đo (bench F).
- Yêu cầu IDR từ client có thể gấp 4 lần/giây khi mất khung liên tục; host gộp 120/250 ms nhưng không nuốt (hoãn).
