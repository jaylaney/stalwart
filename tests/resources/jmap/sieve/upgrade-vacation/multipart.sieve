require ["vacation", "relational", "date"];

if currentdate :value "ge" "iso8601" "2026-12-24T00:00:00Z" {
vacation :mime :subject "Holidays" "Content-Type: multipart/alternative;
 boundary=\"18f038a57b498d08_e1ac500030aaf72c_5a992fbb99dfe628\"

--18f038a57b498d08_e1ac500030aaf72c_5a992fbb99dfe628
Content-Type: text/plain; charset=\"utf-8\"
Content-Transfer-Encoding: 7bit

Away for the holidays.
--18f038a57b498d08_e1ac500030aaf72c_5a992fbb99dfe628
Content-Type: text/html; charset=\"utf-8\"
Content-Transfer-Encoding: 7bit

<p>Away for the <b>holidays</b>.</p>
--18f038a57b498d08_e1ac500030aaf72c_5a992fbb99dfe628--
";
}
