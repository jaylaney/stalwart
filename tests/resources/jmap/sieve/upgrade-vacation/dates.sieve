require ["vacation", "relational", "date"];

if currentdate :value "ge" "iso8601" "2026-12-20T09:30:00Z" {
if currentdate :value "le" "iso8601" "2027-01-04T18:00:00Z" {
vacation :mime :subject "Out of office" "Content-Type: text/plain; charset=\"utf-8\"
Content-Transfer-Encoding: 7bit

I am away until January.
Back on the 4th.";
}
}
