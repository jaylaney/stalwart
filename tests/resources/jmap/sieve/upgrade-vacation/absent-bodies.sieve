require ["vacation", "relational", "date"];

if currentdate :value "le" "iso8601" "2027-02-01T00:00:00Z" {
vacation :mime :subject "Subject only" "Content-Type: text/plain; charset=\"utf-8\"
Content-Transfer-Encoding: 7bit

I am away.";
}
